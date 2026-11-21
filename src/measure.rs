mod bands;
pub mod loudness;
mod musical;
mod peaks;

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::Path;
use std::thread;
use std::time::Instant;

use schemars::JsonSchema;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::commit::commit;
use crate::decode::{self, Samples};
use crate::ffmpeg::{FFMPEG, Log, Pcm, RawInput, Simd};
use crate::notice::{Notice, Warning, WarningCode};
use crate::output::{OutputFile, hex};
use crate::policy::AnalyzerPolicy;
use crate::subprocess::{self, run, run_piped};

use loudness::{Absence, Loudness, Meter, Reading};
use musical::{Bpm, Key};

const AUDIOWAVEFORM: &str = "audiowaveform";
const FPCALC: &str = "fpcalc";
const CHROMAPRINT_ALGORITHM: u32 = 2;
const NEAR_SILENT_DBFS: f64 = -60.0;
const CLIP_RUN: u32 = 3;
// Audibility follows density; an estimate until the deferred listening test
const CLIP_RUNS_PER_MINUTE: f64 = 10.0;
const LONGEST_COUNTED_RUN: u32 = 64;
const PEAKS_FILE: &str = "peaks.dat";
const BANDS_FILE: &str = "bands.bin";
const FINGERPRINT_FILE: &str = "fingerprint.json";

// 4x can miss a peak near Nyquist by 0.1 dB
pub(crate) fn true_peak_chain(rate: u32) -> String {
    format!(
        "aformat=sample_fmts=flt,aresample={}:resampler=soxr:precision=20:cutoff=0.995,aformat=sample_fmts=flt,astats=measure_perchannel=none:measure_overall=Peak_level",
        u64::from(rate) * 8
    )
}

// astats logs its summary at info level and silence as `-inf`; a log without the line is a changed ffmpeg, not silence
pub(crate) fn true_peak_reading(log: &str) -> io::Result<Reading> {
    let Some(printed) = log
        .lines()
        .filter_map(|line| line.split("Peak level dB:").nth(1))
        .next_back()
        .map(str::trim)
    else {
        return Err(io::Error::other("astats reported no true peak"));
    };
    if printed == "-inf" {
        return Ok(Reading::absent(Absence::DigitalSilence));
    }
    match printed.parse::<f64>() {
        Ok(value) if value.is_finite() => Ok(Reading::Value { value }),
        Ok(_) | Err(_) => Err(io::Error::other(format!(
            "astats reported a true peak of {printed}"
        ))),
    }
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Measurements {
    // In probe's layout, so a passthrough base can be checked against the upload
    pub(crate) pcm_sha256: String,
    pub(crate) loudness: Loudness,
    pub(crate) clipping: Clipping,
    pub(crate) peaks: Peaks,
    pub(crate) bands: Bands,
    pub(crate) fingerprint: Fingerprint,
    pub(crate) bpm: Bpm,
    pub(crate) key: Key,
    pub(crate) seconds: Timings,
}

#[derive(Serialize, JsonSchema, Default)]
pub(crate) struct Clipping {
    pub(crate) run_threshold: u32,
    pub(crate) runs: u64,
    pub(crate) runs_per_minute: f64,
    pub(crate) clipped_samples: u64,
    pub(crate) run_lengths: BTreeMap<u32, u64>,
    #[serde(skip)]
    #[schemars(skip)]
    open_runs: Vec<u32>,
}

impl Clipping {
    fn sample(&mut self, channel: usize, sample: i16) {
        let Some(run) = self.open_runs.get_mut(channel) else {
            return;
        };
        if sample == i16::MAX || sample == i16::MIN {
            *run += 1;
            self.clipped_samples += 1;
            return;
        }
        let length = std::mem::take(run);
        self.close(length);
    }

    fn close(&mut self, length: u32) {
        if length == 0 {
            return;
        }
        *self
            .run_lengths
            .entry(length.min(LONGEST_COUNTED_RUN))
            .or_default() += 1;
        if length >= self.run_threshold {
            self.runs += 1;
        }
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "Run and frame counts stay far below 2^52"
    )]
    fn finish(&mut self, frames: u64, rate: u32) {
        for length in std::mem::take(&mut self.open_runs) {
            self.close(length);
        }
        let minutes = frames as f64 / f64::from(rate) / 60.0;
        if minutes > 0.0 {
            self.runs_per_minute = self.runs as f64 / minutes;
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Peaks {
    pub(crate) analyzer: String,
    pub(crate) file: OutputFile,
    pub(crate) pairs: usize,
    pub(crate) overview: Vec<f64>,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Bands {
    pub(crate) analyzer: String,
    pub(crate) file: OutputFile,
    pub(crate) frames: usize,
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Fingerprint {
    Value {
        analyzer: String,
        algorithm: u32,
        file: OutputFile,
        duration_seconds: f64,
        items: usize,
    },
    Absent {
        analyzer: String,
        reason: FingerprintAbsence,
    },
}

#[derive(Serialize, JsonSchema, Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub(crate) enum FingerprintAbsence {
    // Shorter than one fingerprint item
    TooShort,
}

#[derive(Serialize, JsonSchema, Default)]
#[schemars(rename = "MeasureTimings")]
pub(crate) struct Timings {
    pub(crate) decode_loudness_bands: f64,
    pub(crate) peaks: f64,
    pub(crate) fingerprint: f64,
    pub(crate) bpm_key: f64,
    pub(crate) total: f64,
}

pub(crate) fn measure(
    base: &Path,
    out: &Path,
    analyzers: &AnalyzerPolicy,
) -> io::Result<(Measurements, Vec<Warning>)> {
    let started = Instant::now();
    let base_arg = base.to_string_lossy().into_owned();
    let dat_path = out.join(PEAKS_FILE);

    let (decoded, peaks, fingerprint, musical) = thread::scope(|scope| {
        let musical = scope.spawn(|| {
            let started = Instant::now();
            let readings = musical::analyze(base, out, analyzers)?;
            Ok::<_, io::Error>((readings, started.elapsed().as_secs_f64()))
        });
        let peaks = scope.spawn(|| peaks_pass(&base_arg, &dat_path));
        let fingerprint = scope.spawn(|| {
            let started = Instant::now();
            let args = ["-raw", "-signed", "-json", "-length", "0", &base_arg].map(str::to_owned);
            let finished = run(FPCALC, &args)?;
            Ok::<_, io::Error>((finished, started.elapsed().as_secs_f64()))
        });
        let decoded = decode_pass(base);
        (
            decoded,
            peaks
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("peaks thread panicked"))),
            fingerprint
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("fingerprint thread panicked"))),
            musical
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("bpm and key thread panicked"))),
        )
    });
    let decoded = decoded?;
    let (amplitudes, peaks_seconds) = peaks?;
    let (fingerprint_run, fingerprint_seconds) = fingerprint?;
    let ((bpm, key), bpm_key_seconds) = musical?;

    commit(
        &out.join(BANDS_FILE),
        &bands::file(&decoded.levels, decoded.rate),
    )?;
    let fingerprint = fingerprint_reading(&fingerprint_run, out)?;
    let ffmpeg = subprocess::version(FFMPEG, "-version");
    let loudness = decoded
        .meter
        .finish(decoded.true_peak, format!("{ffmpeg}, soxr 8x"));
    let warnings = warnings(&decoded.clipping, &loudness);
    let measurements = Measurements {
        pcm_sha256: decoded.pcm_sha256,
        loudness,
        clipping: decoded.clipping,
        peaks: Peaks {
            analyzer: subprocess::version(AUDIOWAVEFORM, "--version"),
            file: OutputFile::read(out, PEAKS_FILE)?,
            pairs: amplitudes.len(),
            overview: peaks::overview(&amplitudes),
        },
        bands: Bands {
            analyzer: ffmpeg,
            file: OutputFile::read(out, BANDS_FILE)?,
            frames: decoded.levels.len() / bands::BAND_COUNT,
        },
        fingerprint,
        bpm,
        key,
        seconds: Timings {
            decode_loudness_bands: decoded.seconds,
            peaks: peaks_seconds,
            fingerprint: fingerprint_seconds,
            bpm_key: bpm_key_seconds,
            total: started.elapsed().as_secs_f64(),
        },
    };
    Ok((measurements, warnings))
}

fn peaks_pass(base_arg: &str, dat_path: &Path) -> io::Result<(Vec<f64>, f64)> {
    let started = Instant::now();
    let dat_arg = dat_path.to_string_lossy();
    let finished = run(AUDIOWAVEFORM, &peaks::args(base_arg, &dat_arg))?;
    if !finished.succeeded() {
        return Err(finished.failure(AUDIOWAVEFORM));
    }
    let amplitudes = peaks::amplitudes(&fs::read(dat_path)?)?;
    Ok((amplitudes, started.elapsed().as_secs_f64()))
}

fn fingerprint_reading(finished: &subprocess::Finished, out: &Path) -> io::Result<Fingerprint> {
    let analyzer = subprocess::version(FPCALC, "-version");
    if !finished.succeeded() && finished.stderr.contains("Empty fingerprint") {
        return Ok(Fingerprint::Absent {
            analyzer,
            reason: FingerprintAbsence::TooShort,
        });
    }
    if !finished.succeeded() {
        return Err(finished.failure(FPCALC));
    }
    let parsed: serde_json::Value =
        serde_json::from_slice(&finished.stdout).map_err(io::Error::other)?;
    commit(&out.join(FINGERPRINT_FILE), &finished.stdout)?;
    Ok(Fingerprint::Value {
        analyzer,
        algorithm: CHROMAPRINT_ALGORITHM,
        file: OutputFile::read(out, FINGERPRINT_FILE)?,
        duration_seconds: parsed
            .get("duration")
            .and_then(serde_json::Value::as_f64)
            .unwrap_or_default(),
        items: parsed
            .get("fingerprint")
            .and_then(serde_json::Value::as_array)
            .map_or(0, Vec::len),
    })
}

fn warnings(clipping: &Clipping, loudness: &Loudness) -> Vec<Warning> {
    let mut warnings = Vec::new();
    if clipping.runs_per_minute >= CLIP_RUNS_PER_MINUTE {
        warnings.push(Notice::new(
            WarningCode::Clipping,
            format!(
                "{} runs of {CLIP_RUN}+ samples at full scale, {:.1} a minute",
                clipping.runs, clipping.runs_per_minute
            ),
        ));
    }
    match loudness.sample_peak_dbfs {
        Reading::Value { value } if value < NEAR_SILENT_DBFS => {
            warnings.push(Notice::new(
                WarningCode::NearSilent,
                format!("peak {value:.1} dBFS"),
            ));
        }
        Reading::Absent { .. } => {
            warnings.push(Notice::new(WarningCode::NearSilent, "digital silence"));
        }
        Reading::Value { .. } => {}
    }
    warnings
}

struct Decoded {
    meter: Meter,
    clipping: Clipping,
    levels: Vec<u8>,
    rate: u32,
    true_peak: Reading,
    pcm_sha256: String,
    seconds: f64,
}

fn decode_pass(base: &Path) -> io::Result<Decoded> {
    let started = Instant::now();
    let (mut decoder, spec) = decode::open_known(base)?;
    let (rate, channels) = (spec.rate, spec.channels);
    let mut meter = Meter::new(channels, rate).map_err(io::Error::other)?;
    let mut clipping = Clipping {
        run_threshold: CLIP_RUN,
        open_runs: vec![0; channels],
        ..Clipping::default()
    };
    let mut args = RawInput {
        pcm: Pcm::S16,
        rate,
        channels,
        log: Log::Info,
        simd: Simd::On,
    }
    .args();
    args.extend(
        [
            "-filter_complex",
            &format!(
                "[0:a]asplit=2[to_bands][to_peak];{};[to_peak]{},anullsink",
                bands::filter("to_bands", channels),
                true_peak_chain(rate)
            ),
            "-map",
            "[bands]",
            "-f",
            "f32le",
            "pipe:1",
        ]
        .map(str::to_owned),
    );
    let mut hasher = Sha256::new();
    let (levels, log) = run_piped(
        FFMPEG,
        &args,
        |stdin| {
            let mut floats: Vec<f64> = Vec::new();
            let mut bytes: Vec<u8> = Vec::new();
            let mut wide_bytes: Vec<u8> = Vec::new();
            while let Some(chunk) = decoder.next()? {
                let Samples::Int(wide) = chunk.samples else {
                    return Err(io::Error::other("base decodes to float samples"));
                };
                floats.clear();
                bytes.clear();
                wide_bytes.clear();
                for (index, sample) in wide.iter().enumerate() {
                    wide_bytes.extend_from_slice(&sample.to_le_bytes());
                    let narrow = i16::try_from(sample >> 16).unwrap_or_default();
                    clipping.sample(index % channels, narrow);
                    floats.push(f64::from(narrow) / 32_768.0);
                    bytes.extend_from_slice(&narrow.to_le_bytes());
                }
                hasher.update(&wide_bytes);
                meter.add(&floats).map_err(io::Error::other)?;
                stdin.write_all(&bytes)?;
            }
            Ok(())
        },
        bands::reduce,
    )?;
    clipping.finish(decoder.frames(), rate);
    Ok(Decoded {
        meter,
        clipping,
        levels,
        rate,
        true_peak: true_peak_reading(&log)?,
        pcm_sha256: hex(&hasher.finalize()),
        seconds: started.elapsed().as_secs_f64(),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    // etherloom takes the ReplayGain peak and playback headroom from this, so a log without the line must not read as silence
    #[test]
    fn only_astats_minus_inf_reads_as_digital_silence() {
        let silent = true_peak_reading("[Parsed_astats_4 @ 0x1] Peak level dB: -inf\n").unwrap();
        assert!(matches!(
            silent,
            Reading::Absent {
                reason: Absence::DigitalSilence
            }
        ));
        let loud = true_peak_reading("[Parsed_astats_4 @ 0x1] Peak level dB: -0.512345\n").unwrap();
        assert_eq!(loud.value(), Some(-0.512_345));
        assert!(true_peak_reading("").is_err());
        assert!(true_peak_reading("[Parsed_astats_4 @ 0x1] Peak level dB: nan\n").is_err());
    }
}
