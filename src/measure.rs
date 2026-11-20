mod bands;
pub mod loudness;
pub mod musical;
mod peaks;

use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Instant;

use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::commit::commit;
use crate::policy::AnalyzerPolicy;
use crate::probe::{self, Notice, Report};
use crate::subprocess::{self, run, run_piped};

use loudness::{Loudness, Meter, Reading};
use musical::{Bpm, Key};

const FFMPEG: &str = "ffmpeg";
const AUDIOWAVEFORM: &str = "audiowaveform";
const FPCALC: &str = "fpcalc";
const CHROMAPRINT_ALGORITHM: u32 = 2;
const NEAR_SILENT_DBFS: f64 = -60.0;
const CLIP_RUN: u32 = 3;
// Audibility follows density; an estimate until the deferred listening test
const CLIP_RUNS_PER_MINUTE: f64 = 10.0;
const LONGEST_COUNTED_RUN: u32 = 64;

// 4x can miss a peak near Nyquist by 0.1 dB
pub(crate) fn true_peak_chain(rate: u32) -> String {
    format!(
        "aformat=sample_fmts=flt,aresample={}:resampler=soxr:precision=20:cutoff=0.995,aformat=sample_fmts=flt,astats=measure_perchannel=none:measure_overall=Peak_level",
        u64::from(rate) * 8
    )
}

// astats logs its summary at info level; silence reads `-inf`, which does not parse
pub(crate) fn true_peak_reading(log: &str) -> Reading {
    log.lines()
        .filter_map(|line| line.split("Peak level dB:").nth(1))
        .next_back()
        .and_then(|value| value.trim().parse::<f64>().ok())
        .filter(|value| value.is_finite())
        .map_or(Reading::Absent("digital silence"), Reading::Value)
}

#[derive(Serialize)]
pub(crate) struct Measurements {
    pub(crate) input_sha256: String,
    pub(crate) loudness: Loudness,
    pub(crate) clipping: Clipping,
    pub(crate) peaks: Peaks,
    pub(crate) bands: Bands,
    pub(crate) fingerprint: Fingerprint,
    pub(crate) bpm: Bpm,
    pub(crate) key: Key,
    pub(crate) warnings: Vec<Notice>,
    pub(crate) seconds: Timings,
}

#[derive(Serialize, Default)]
pub(crate) struct Clipping {
    pub(crate) run_threshold: u32,
    pub(crate) runs: u64,
    pub(crate) runs_per_minute: f64,
    pub(crate) clipped_samples: u64,
    pub(crate) run_lengths: BTreeMap<u32, u64>,
    #[serde(skip)]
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

#[derive(Serialize)]
pub(crate) struct Peaks {
    pub(crate) analyzer: String,
    pub(crate) path: PathBuf,
    pub(crate) pairs: usize,
    pub(crate) overview: Vec<f64>,
}

#[derive(Serialize)]
pub(crate) struct Bands {
    pub(crate) analyzer: String,
    pub(crate) path: PathBuf,
    pub(crate) frames: usize,
}

#[derive(Serialize)]
#[serde(untagged)]
pub(crate) enum Fingerprint {
    Value {
        analyzer: String,
        algorithm: u32,
        path: PathBuf,
        duration_seconds: f64,
        items: usize,
    },
    Absent {
        analyzer: String,
        absent: &'static str,
    },
}

#[derive(Serialize, Default)]
pub(crate) struct Timings {
    pub(crate) decode_loudness_bands: f64,
    pub(crate) peaks: f64,
    pub(crate) fingerprint: f64,
    pub(crate) bpm_key: f64,
    pub(crate) total: f64,
}

fn notice(code: &'static str, detail: String) -> Notice {
    Notice { code, detail }
}

pub(crate) fn file_sha256(path: &Path) -> io::Result<String> {
    let mut file = File::open(path)?;
    let mut hasher = Sha256::new();
    let mut chunk = vec![0_u8; 1 << 20];
    loop {
        let read = file.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        hasher.update(chunk.get(..read).unwrap_or_default());
    }
    Ok(hasher
        .finalize()
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 0xf])
        .filter_map(|nibble| char::from_digit(u32::from(nibble), 16))
        .collect())
}

pub(crate) fn measure(
    base: &Path,
    out: &Path,
    analyzers: &AnalyzerPolicy,
) -> io::Result<Measurements> {
    let started = Instant::now();
    let input_sha256 = file_sha256(base)?;
    let base_arg = base.to_string_lossy().into_owned();
    let dat_path = out.join("peaks.dat");
    let bands_path = out.join("bands.bin");
    let fingerprint_path = out.join("fingerprint.json");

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
    let (meter, clipping, levels, rate, true_peak, decode_seconds) = decoded?;
    let (amplitudes, peaks_seconds) = peaks?;
    let (fingerprint_run, fingerprint_seconds) = fingerprint?;
    let ((bpm, key), bpm_key_seconds) = musical?;

    commit(&bands_path, &bands::file(&levels, rate))?;
    let fingerprint = fingerprint_reading(&fingerprint_run, fingerprint_path)?;
    let ffmpeg = subprocess::version(FFMPEG, "-version");
    let loudness = meter.finish(true_peak, format!("{ffmpeg}, soxr 8x"));
    let warnings = warnings(&clipping, &loudness);
    Ok(Measurements {
        input_sha256,
        loudness,
        clipping,
        peaks: Peaks {
            analyzer: subprocess::version(AUDIOWAVEFORM, "--version"),
            path: dat_path,
            pairs: amplitudes.len(),
            overview: peaks::overview(&amplitudes),
        },
        bands: Bands {
            analyzer: ffmpeg,
            path: bands_path,
            frames: levels.len() / bands::BAND_COUNT,
        },
        fingerprint,
        bpm,
        key,
        warnings,
        seconds: Timings {
            decode_loudness_bands: decode_seconds,
            peaks: peaks_seconds,
            fingerprint: fingerprint_seconds,
            bpm_key: bpm_key_seconds,
            total: started.elapsed().as_secs_f64(),
        },
    })
}

fn peaks_pass(base_arg: &str, dat_path: &Path) -> io::Result<(Vec<f64>, f64)> {
    let started = Instant::now();
    let dat_arg = dat_path.to_string_lossy();
    let finished = run(AUDIOWAVEFORM, &peaks::args(base_arg, &dat_arg))?;
    if !finished.succeeded {
        return Err(io::Error::other(format!(
            "{AUDIOWAVEFORM}: {}",
            finished.stderr.trim()
        )));
    }
    let amplitudes = peaks::amplitudes(&fs::read(dat_path)?)?;
    Ok((amplitudes, started.elapsed().as_secs_f64()))
}

fn fingerprint_reading(finished: &subprocess::Finished, path: PathBuf) -> io::Result<Fingerprint> {
    let analyzer = subprocess::version(FPCALC, "-version");
    if !finished.succeeded && finished.stderr.contains("Empty fingerprint") {
        return Ok(Fingerprint::Absent {
            analyzer,
            absent: "too short for one fingerprint item",
        });
    }
    if !finished.succeeded {
        return Err(io::Error::other(format!(
            "{FPCALC}: {}",
            finished.stderr.trim()
        )));
    }
    let parsed: serde_json::Value =
        serde_json::from_slice(&finished.stdout).map_err(io::Error::other)?;
    commit(&path, &finished.stdout)?;
    Ok(Fingerprint::Value {
        analyzer,
        algorithm: CHROMAPRINT_ALGORITHM,
        path,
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

fn warnings(clipping: &Clipping, loudness: &Loudness) -> Vec<Notice> {
    let mut warnings = Vec::new();
    if clipping.runs_per_minute >= CLIP_RUNS_PER_MINUTE {
        warnings.push(notice(
            "clipping",
            format!(
                "{} runs of {CLIP_RUN}+ samples at full scale, {:.1} a minute",
                clipping.runs, clipping.runs_per_minute
            ),
        ));
    }
    match loudness.sample_peak_dbfs {
        Reading::Value(peak) if peak < NEAR_SILENT_DBFS => {
            warnings.push(notice("near_silent", format!("peak {peak:.1} dBFS")));
        }
        Reading::Absent(_) => warnings.push(notice("near_silent", "digital silence".to_owned())),
        Reading::Value(_) => {}
    }
    warnings
}

type Decoded = (Meter, Clipping, Vec<u8>, u32, Reading, f64);

fn decode_pass(base: &Path) -> io::Result<Decoded> {
    let started = Instant::now();
    let Some(mut source) = probe::open(base, &mut Report::default())? else {
        return Err(io::Error::other("base does not open"));
    };
    let (Some(rate), Some(channels)) = (
        source.params.sample_rate,
        source
            .params
            .channels
            .as_ref()
            .map(symphonia::core::audio::Channels::count),
    ) else {
        return Err(io::Error::other("base has no rate or channels"));
    };
    let mut meter = Meter::new(channels, rate).map_err(io::Error::other)?;
    let mut clipping = Clipping {
        run_threshold: CLIP_RUN,
        open_runs: vec![0; channels],
        ..Clipping::default()
    };
    let layout = if channels == 1 { "mono" } else { "stereo" };
    let args = [
        "-nostdin",
        "-hide_banner",
        "-nostats",
        "-v",
        "info",
        "-f",
        "s16le",
        "-ar",
        &rate.to_string(),
        "-ch_layout",
        layout,
        "-i",
        "pipe:0",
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
    .map(str::to_owned);
    let mut frames = 0_u64;
    let (levels, log) = run_piped(
        FFMPEG,
        &args,
        |stdin| {
            let mut wide: Vec<i32> = Vec::new();
            let mut floats: Vec<f64> = Vec::new();
            let mut bytes: Vec<u8> = Vec::new();
            while let Some(buffer) = source.next_buffer().map_err(io::Error::other)? {
                crate::cancel::check()?;
                buffer.copy_to_vec_interleaved(&mut wide);
                frames += (wide.len() / channels) as u64;
                floats.clear();
                bytes.clear();
                for (index, sample) in wide.iter().enumerate() {
                    let narrow = i16::try_from(sample >> 16).unwrap_or_default();
                    clipping.sample(index % channels, narrow);
                    floats.push(f64::from(narrow) / 32_768.0);
                    bytes.extend_from_slice(&narrow.to_le_bytes());
                }
                meter.add(&floats).map_err(io::Error::other)?;
                stdin.write_all(&bytes)?;
            }
            Ok(())
        },
        bands::reduce,
    )?;
    clipping.finish(frames, rate);
    let true_peak = true_peak_reading(&log);
    Ok((
        meter,
        clipping,
        levels,
        rate,
        true_peak,
        started.elapsed().as_secs_f64(),
    ))
}
