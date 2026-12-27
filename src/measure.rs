pub mod loudness;
mod musical;
mod wavedata;

use std::collections::{BTreeMap, BTreeSet};
use std::io::{self, Write};
use std::path::Path;
use std::thread::{self, ScopedJoinHandle};
use std::time::Instant;

use clap::ValueEnum;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::commit::commit;
use crate::decode::{self, Decoder, Samples};
use crate::fault;
use crate::ffmpeg::{FFMPEG, Log, Pcm, RawInput, Simd};
use crate::notice::{Notice, Warning, WarningCode};
use crate::output::{OutputFile, hex};
use crate::policy::{FingerprintPolicy, Policy, WaveformPolicy};
use crate::recipe;
use crate::subprocess::{self, run, run_piped};

use loudness::{Absence, Loudness, Meter, Reading};
use musical::{Bpm, Key};

const FPCALC: &str = "fpcalc";
// fpcalc words this differently for very short audio, below about 64 frames
const TOO_SHORT: [&str; 2] = ["Empty fingerprint", "Not enough audio data"];
const NEAR_SILENT_DBFS: f64 = -60.0;
const CLIP_RUN: u32 = 3;
// Audibility follows density; an estimate, not yet checked by ear
const CLIP_RUNS_PER_MINUTE: f64 = 10.0;
const LONGEST_COUNTED_RUN: u32 = 64;

#[derive(ValueEnum, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Analysis {
    Waveform,
    Fingerprint,
    Bpm,
    Key,
}

pub(crate) fn selection(analyses: &[Analysis]) -> io::Result<BTreeSet<Analysis>> {
    let wanted: BTreeSet<Analysis> = analyses.iter().copied().collect();
    if wanted.len() != analyses.len() {
        return Err(fault::caller("--analyses names an analysis twice"));
    }
    Ok(wanted)
}

// 4x can miss a peak near Nyquist by 0.1 dB
pub(crate) fn true_peak_chain(rate: u32) -> String {
    format!(
        "aformat=sample_fmts=flt,aresample={}:resampler=soxr:precision=20:cutoff=0.995,aformat=sample_fmts=flt,astats=measure_perchannel=none:measure_overall=Peak_level",
        u64::from(rate) * 8
    )
}

// astats logs silence as `-inf`, so a missing line is an error, never an absent reading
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

// An analysis the caller did not ask for has no key, so `absent` only ever means it ran and gave no reading
#[derive(Serialize, JsonSchema)]
pub(crate) struct Measurements {
    // In probe's layout, so a passthrough base can be checked against the upload
    pub(crate) pcm_sha256: String,
    pub(crate) loudness: Loudness,
    pub(crate) clipping: Clipping,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) waveform: Option<Waveform>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fingerprint: Option<Fingerprint>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bpm: Option<Bpm>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) key: Option<Key>,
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
pub(crate) struct Waveform {
    pub(crate) file: OutputFile,
    pub(crate) recipe: String,
    pub(crate) analyzer: String,
    #[serde(flatten)]
    pub(crate) facts: wavedata::Facts,
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Fingerprint {
    Value {
        recipe: String,
        analyzer: String,
        algorithm: u32,
        // fpcalc's compressed form, which AcoustID's API takes; the raw integers decode from it
        fingerprint: String,
        duration_seconds: f64,
    },
    Absent {
        recipe: String,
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

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "MeasureTimings")]
pub(crate) struct Timings {
    pub(crate) decode: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) fingerprint: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) bpm_key: Option<f64>,
    pub(crate) total: f64,
}

pub(crate) fn measure(
    base: &Path,
    out: &Path,
    wanted: &BTreeSet<Analysis>,
    policy: &Policy,
) -> io::Result<(Measurements, Vec<Warning>)> {
    let started = Instant::now();
    let base_arg = base.to_string_lossy().into_owned();
    let waveform_policy = wanted
        .contains(&Analysis::Waveform)
        .then_some(&policy.waveform);
    let wants_fingerprint = wanted.contains(&Analysis::Fingerprint);
    let wants_musical = wanted.contains(&Analysis::Bpm) || wanted.contains(&Analysis::Key);

    let (decoded, fingerprint, musical) = thread::scope(|scope| {
        let musical = wants_musical.then(|| {
            scope.spawn(|| {
                let started = Instant::now();
                let readings = musical::analyze(base, out, wanted, &policy.analyzers)?;
                Ok((readings, started.elapsed().as_secs_f64()))
            })
        });
        let fingerprint = wants_fingerprint.then(|| {
            scope.spawn(|| {
                let started = Instant::now();
                let finished = run(FPCALC, &fingerprint_args(&policy.fingerprint, &base_arg))?;
                Ok((finished, started.elapsed().as_secs_f64()))
            })
        });
        let decoded = decode_pass(base, waveform_policy);
        (
            decoded,
            fingerprint.map(|handle| join(handle, "fingerprint")),
            musical.map(|handle| join(handle, "bpm and key")),
        )
    });
    let decoded = decoded?;
    let (fingerprint_run, fingerprint_seconds) = fingerprint.transpose()?.unzip();
    let (musical, bpm_key_seconds) = musical.transpose()?.unzip();
    let (bpm, key) = musical.unwrap_or_default();

    let ffmpeg = subprocess::version(FFMPEG, "-version")?;
    let waveform = decoded
        .waveform
        .map(|(pairs, bands)| {
            let analyzer = ffmpeg.clone();
            write_waveform(out, pairs, &bands, decoded.rate, analyzer, &policy.waveform)
        })
        .transpose()?;
    let fingerprint = fingerprint_run
        .map(|finished| fingerprint_reading(&finished, &policy.fingerprint))
        .transpose()?;
    let loudness = decoded
        .meter
        .finish(decoded.true_peak, format!("{ffmpeg}, soxr 8x"));
    let warnings = warnings(&decoded.clipping, &loudness);
    let measurements = Measurements {
        pcm_sha256: decoded.pcm_sha256,
        loudness,
        clipping: decoded.clipping,
        waveform,
        fingerprint,
        bpm,
        key,
        seconds: Timings {
            decode: decoded.seconds,
            fingerprint: fingerprint_seconds,
            bpm_key: bpm_key_seconds,
            total: started.elapsed().as_secs_f64(),
        },
    };
    Ok((measurements, warnings))
}

fn join<T>(handle: ScopedJoinHandle<'_, io::Result<T>>, name: &str) -> io::Result<T> {
    handle
        .join()
        .unwrap_or_else(|_| Err(io::Error::other(format!("{name} thread panicked"))))
}

fn write_waveform(
    out: &Path,
    pairs: wavedata::Pairs,
    bands: &wavedata::BandLevels,
    rate: u32,
    analyzer: String,
    policy: &WaveformPolicy,
) -> io::Result<Waveform> {
    let (file, facts) = wavedata::write(pairs, bands, rate, policy)?;
    commit(&out.join(wavedata::FILE), &file)?;
    Ok(Waveform {
        file: OutputFile::read(out, wavedata::FILE)?,
        recipe: recipe::of(policy)?,
        analyzer,
        facts,
    })
}

fn fingerprint_args(policy: &FingerprintPolicy, base: &str) -> Vec<String> {
    [
        "-json",
        "-algorithm",
        &policy.algorithm.to_string(),
        "-length",
        &policy.length_seconds.to_string(),
        base,
    ]
    .map(str::to_owned)
    .to_vec()
}

#[derive(Deserialize)]
struct Printed {
    duration: f64,
    fingerprint: String,
}

fn fingerprint_reading(
    finished: &subprocess::Finished,
    policy: &FingerprintPolicy,
) -> io::Result<Fingerprint> {
    let analyzer = subprocess::version(FPCALC, "-version")?;
    let recipe = recipe::of(policy)?;
    let too_short = TOO_SHORT
        .iter()
        .any(|message| finished.stderr.contains(message));
    if !finished.succeeded() && too_short {
        return Ok(Fingerprint::Absent {
            recipe,
            analyzer,
            reason: FingerprintAbsence::TooShort,
        });
    }
    if !finished.succeeded() {
        return Err(finished.failure(FPCALC));
    }
    let printed: Printed = serde_json::from_slice(&finished.stdout).map_err(io::Error::other)?;
    Ok(Fingerprint::Value {
        recipe,
        analyzer,
        algorithm: policy.algorithm,
        fingerprint: printed.fingerprint,
        duration_seconds: printed.duration,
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
    waveform: Option<(wavedata::Pairs, wavedata::BandLevels)>,
    rate: u32,
    true_peak: Reading,
    pcm_sha256: String,
    seconds: f64,
}

// ffmpeg always takes two channels, a mono base as `L = R`, so the waveform has one path and the true peak reads the same
fn decode_pass(base: &Path, waveform: Option<&WaveformPolicy>) -> io::Result<Decoded> {
    let started = Instant::now();
    let (mut decoder, spec) = decode::open_known(base)?;
    let (rate, channels) = (spec.rate, spec.channels);
    let mut meter = Meter::new(channels, rate).map_err(io::Error::other)?;
    let mut args = RawInput {
        pcm: Pcm::S16,
        rate,
        channels: 2,
        log: Log::Info,
        simd: Simd::On,
    }
    .args();
    let peak = true_peak_chain(rate);
    if let Some(policy) = waveform {
        let bands = wavedata::filter("to_bands", policy);
        let graph = format!("[0:a]asplit=2[to_bands][to_peak];{bands};[to_peak]{peak},anullsink");
        args.extend(
            [
                "-filter_complex",
                &graph,
                "-map",
                "[bands]",
                "-f",
                "f32le",
                "pipe:1",
            ]
            .map(str::to_owned),
        );
    } else {
        args.extend(["-af", &peak, "-f", "null", "-"].map(str::to_owned));
    }
    let mut tally = Tally::new(channels, waveform.map(|_| wavedata::Pairs::default()));
    let (bands, log) = run_piped(
        FFMPEG,
        &args,
        |stdin| feed(&mut decoder, channels, &mut tally, &mut meter, stdin),
        |stdout| {
            if waveform.is_some() {
                return wavedata::reduce_bands(stdout).map(Some);
            }
            io::copy(stdout, &mut io::sink()).map(|_| None)
        },
    )?;
    let Tally {
        mut clipping,
        pairs,
        hasher,
        ..
    } = tally;
    clipping.finish(decoder.frames(), rate);
    Ok(Decoded {
        meter,
        clipping,
        waveform: pairs.zip(bands),
        rate,
        true_peak: true_peak_reading(&log)?,
        pcm_sha256: hex(&hasher.finalize()),
        seconds: started.elapsed().as_secs_f64(),
    })
}

fn feed(
    decoder: &mut Decoder,
    channels: usize,
    tally: &mut Tally,
    meter: &mut Meter,
    out: &mut dyn Write,
) -> io::Result<()> {
    while let Some(chunk) = decoder.next()? {
        let Samples::Int(wide) = chunk.samples else {
            return Err(io::Error::other("base decodes to float samples"));
        };
        tally.chunk(wide, channels);
        meter.add(&tally.floats).map_err(io::Error::other)?;
        out.write_all(&tally.bytes)?;
    }
    decoder.require_md5()
}

struct Tally {
    clipping: Clipping,
    pairs: Option<wavedata::Pairs>,
    hasher: Sha256,
    floats: Vec<f64>,
    bytes: Vec<u8>,
    wide_bytes: Vec<u8>,
}

impl Tally {
    fn new(channels: usize, pairs: Option<wavedata::Pairs>) -> Self {
        Self {
            clipping: Clipping {
                run_threshold: CLIP_RUN,
                open_runs: vec![0; channels],
                ..Clipping::default()
            },
            pairs,
            hasher: Sha256::new(),
            floats: Vec::new(),
            bytes: Vec::new(),
            wide_bytes: Vec::new(),
        }
    }

    fn chunk(&mut self, wide: &[i32], channels: usize) {
        self.floats.clear();
        self.bytes.clear();
        self.wide_bytes.clear();
        for frame in wide.chunks_exact(channels) {
            self.frame(frame);
        }
        self.hasher.update(&self.wide_bytes);
    }

    fn frame(&mut self, frame: &[i32]) {
        let mut narrow = [0_i16; 2];
        for (channel, sample) in frame.iter().enumerate() {
            self.wide_bytes.extend_from_slice(&sample.to_le_bytes());
            let value = i16::try_from(sample >> 16).unwrap_or_default();
            self.clipping.sample(channel, value);
            self.floats.push(f64::from(value) / 32_768.0);
            if let Some(slot) = narrow.get_mut(channel) {
                *slot = value;
            }
        }
        let [left, mut right] = narrow;
        if frame.len() == 1 {
            right = left;
        }
        if let Some(pairs) = &mut self.pairs {
            pairs.add(left, right);
        }
        self.bytes.extend_from_slice(&left.to_le_bytes());
        self.bytes.extend_from_slice(&right.to_le_bytes());
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fault::{self, Class};

    #[test]
    fn a_base_whose_md5_does_not_match_is_never_measured() {
        for (name, expected) in [
            ("flac-s16.flac", None),
            ("flac-md5-mismatch.flac", Some(Class::Internal)),
            ("flac-md5-unset.flac", Some(Class::Internal)),
        ] {
            let (mut decoder, spec) = decode::open_fixture(name);
            let fed = feed(
                &mut decoder,
                spec.channels,
                &mut Tally::new(spec.channels, None),
                &mut Meter::new(spec.channels, spec.rate).unwrap(),
                &mut io::sink(),
            );
            let class = fed.as_ref().err().map(fault::class);
            assert_eq!(class, expected, "{name}: {fed:?}");
        }
    }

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
