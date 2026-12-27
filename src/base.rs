use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::path::Path;
use std::time::Instant;

use schemars::JsonSchema;
use serde::Serialize;

use crate::decode::{self, Samples};
use crate::ffmpeg::{FFMPEG, Log, Pcm, RawInput, Simd};
use crate::measure::loudness::{Absence, Reading};
use crate::notice::{Notice, Warning, WarningCode};
use crate::output::OutputFile;
use crate::policy::BasePolicy;
use crate::probe::{Report, SampleFormat};
use crate::recipe;
use crate::subprocess::run_piped;

pub(crate) const FILE: &str = "base.flac";
// ffmpeg 8.1's choice at 44.1 kHz, written out since 9.0 takes the size of the first frame it is fed
const FLAC_BLOCK_SIZE: &str = "4608";

#[derive(Serialize, JsonSchema)]
pub(crate) struct Base {
    pub(crate) file: OutputFile,
    pub(crate) recipe: String,
    // The upload's samples reach the base unchanged
    pub(crate) passthrough: bool,
    pub(crate) filter: Option<String>,
    pub(crate) resampled: Option<Resampled>,
    pub(crate) gain_db: Option<f64>,
    pub(crate) seconds: f64,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Resampled {
    pub(crate) from_rate: u32,
    // Before the gain, which this peak decides
    pub(crate) peak_dbfs: Reading,
}

#[derive(Clone, Copy)]
enum Input {
    Int,
    Float,
}

impl Input {
    fn pcm(self) -> Pcm {
        match self {
            Self::Int => Pcm::S32,
            Self::Float => Pcm::F64,
        }
    }
}

pub(crate) fn make(
    source: &Path,
    report: &Report,
    out: &Path,
    policy: &BasePolicy,
) -> io::Result<(Base, Vec<Warning>)> {
    let started = Instant::now();
    let (Some(rate), Some(channels)) = (report.sample_rate, report.channels) else {
        return Err(io::Error::other("probe reported no rate or channels"));
    };
    let input = match report.sample_format {
        Some(SampleFormat::F32 | SampleFormat::F64) => Input::Float,
        Some(SampleFormat::Int) | None => Input::Int,
    };
    let bits = report.bits_per_sample.unwrap_or(u32::MAX);
    let resample = rate != policy.sample_rate;
    let mut warnings = Vec::new();

    // Double on both sides of the resample, or `aresample` negotiates s16 and clips the overs before the gain
    let mut filters: Vec<String> = Vec::new();
    if resample {
        filters.extend([
            "aformat=sample_fmts=dbl".to_owned(),
            format!(
                "aresample={}:resampler=soxr:precision={}:cutoff={}",
                policy.sample_rate, policy.soxr_precision, policy.soxr_cutoff
            ),
            "aformat=sample_fmts=dbl".to_owned(),
        ]);
    }

    // Integer audio at the base rate cannot exceed full scale; a resample's ringing or a float source can
    let mut resampled = None;
    let mut peak_dbfs = None;
    if resample {
        let peak = resampled_peak(
            source,
            report.decoded_frames,
            input,
            rate,
            channels,
            &filters,
        )?;
        resampled = Some(Resampled {
            from_rate: rate,
            peak_dbfs: peak,
        });
        peak_dbfs = peak.value();
    } else if matches!(input, Input::Float) {
        peak_dbfs = report.peak_dbfs.and_then(Reading::value);
    }
    let mut gain_db = None;
    if let Some(peak) = peak_dbfs
        && peak > 0.0
    {
        let gain = -(peak + policy.headroom_db);
        let gain = format!("{gain:.6}");
        if !resample {
            filters.push("aformat=sample_fmts=dbl".to_owned());
        }
        filters.push(format!("volume={gain}dB:precision=double"));
        gain_db = gain.parse().ok();
        warnings.push(Notice::new(
            WarningCode::GainReduced,
            format!("{gain} dB for a peak of {peak:+.2} dBFS"),
        ));
    }

    let claims_too_little = bits <= policy.bits && report.exceeds_16_bits;
    let passthrough =
        matches!(input, Input::Int) && bits <= policy.bits && !report.exceeds_16_bits && !resample;
    if !passthrough {
        filters.push(format!("aresample=osf=s16:dither_method={}", policy.dither));
        let from = match input {
            Input::Float => "float".to_owned(),
            Input::Int if claims_too_little => format!("over {bits}-bit"),
            Input::Int => format!("{bits}-bit"),
        };
        warnings.push(Notice::new(
            WarningCode::ResolutionReduced,
            format!(
                "{from} {rate} Hz to {}-bit {} Hz",
                policy.bits, policy.sample_rate
            ),
        ));
    }

    let output = out.join(FILE);
    let partial = output.with_extension("flac.partial");
    let mut args = input_args(input, rate, channels);
    let filter = (!filters.is_empty()).then(|| filters.join(","));
    if let Some(chain) = &filter {
        args.extend(["-af".to_owned(), chain.clone()]);
    }
    args.extend(encode_args(policy, &partial));
    run_piped(
        FFMPEG,
        &args,
        |stdin| feed(source, input, report.decoded_frames, stdin),
        |stdout| io::copy(stdout, &mut io::sink()),
    )?;
    fs::rename(&partial, &output)?;
    let base = Base {
        file: OutputFile::read(out, FILE)?,
        recipe: recipe::of(policy)?,
        passthrough,
        filter,
        resampled,
        gain_db,
        seconds: started.elapsed().as_secs_f64(),
    };
    Ok((base, warnings))
}

// soxr rounds the resampled length to the nearest frame, so one or two frames at a high rate can round down to none
pub(crate) fn keeps_a_frame(frames: u64, rate: u32, policy: &BasePolicy) -> bool {
    2 * frames * u64::from(policy.sample_rate) >= u64::from(rate)
}

fn input_args(input: Input, rate: u32, channels: usize) -> Vec<String> {
    RawInput {
        pcm: input.pcm(),
        rate,
        channels,
        log: Log::Error,
        simd: Simd::Off,
    }
    .args()
}

// Bit-exact keeps ffmpeg's version string out of the FLAC, so an upgrade alone cannot move base bytes
fn encode_args(policy: &BasePolicy, output: &Path) -> Vec<String> {
    let level = policy.flac_compression_level.to_string();
    let mut args = [
        "-sample_fmt",
        "s16",
        "-c:a",
        "flac",
        "-compression_level",
        &level,
        "-frame_size",
        FLAC_BLOCK_SIZE,
        "-fflags",
        "+bitexact",
        "-flags:a",
        "+bitexact",
        "-f",
        "flac",
        "-y",
    ]
    .map(str::to_owned)
    .to_vec();
    args.push(output.to_string_lossy().into_owned());
    args
}

// A second decode costs less than a temp file of resampled f64, which a 12 h upload would run to 30 GB
fn resampled_peak(
    source: &Path,
    frames: u64,
    input: Input,
    rate: u32,
    channels: usize,
    filters: &[String],
) -> io::Result<Reading> {
    let mut args = input_args(input, rate, channels);
    args.extend(["-af", &filters.join(","), "-f", "f64le", "pipe:1"].map(str::to_owned));
    let (peak, _) = run_piped(
        FFMPEG,
        &args,
        |stdin| feed(source, input, frames, stdin),
        |stdout| peak_of(stdout),
    )?;
    if peak > 0.0 {
        return Ok(Reading::Value {
            value: 20.0 * peak.log10(),
        });
    }
    Ok(Reading::absent(Absence::DigitalSilence))
}

fn peak_of(stdout: &mut dyn Read) -> io::Result<f64> {
    let mut reader = BufReader::with_capacity(1 << 20, stdout);
    let mut bytes = [0_u8; 8];
    let mut peak = 0.0_f64;
    loop {
        match reader.read_exact(&mut bytes) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(peak),
            Err(error) => return Err(error),
        }
        let sample = f64::from_le_bytes(bytes);
        // `f64::max` ignores a NaN, so without this check a resample that overflowed would look like silence
        if !sample.is_finite() {
            return Err(io::Error::other("the resample gave a non-finite sample"));
        }
        peak = peak.max(sample.abs());
    }
}

// Stops at probe's count, so a short tail probe accepted never reaches the end-of-stream error behind it
fn feed(source: &Path, input: Input, frames: u64, out: &mut dyn Write) -> io::Result<()> {
    let (mut decoder, _) = decode::open_known(source)?;
    let mut bytes: Vec<u8> = Vec::new();
    while decoder.frames() < frames {
        let fed = decoder.frames();
        let Some(chunk) = decoder.next()? else {
            return Err(io::Error::other(format!(
                "source ended at {fed} of {frames} frames"
            )));
        };
        bytes.clear();
        match (input, chunk.samples) {
            (Input::Int, Samples::Int(ints)) => {
                for sample in ints {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                }
            }
            (Input::Float, Samples::Float(floats)) => {
                for sample in floats {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                }
            }
            (Input::Int, Samples::Float(_)) | (Input::Float, Samples::Int(_)) => {
                return Err(io::Error::other(
                    "source decodes to another sample format than probe saw",
                ));
            }
        }
        out.write_all(&bytes)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn peak(samples: &[f64]) -> io::Result<f64> {
        let bytes: Vec<u8> = samples
            .iter()
            .flat_map(|sample| sample.to_le_bytes())
            .collect();
        peak_of(&mut bytes.as_slice())
    }

    #[test]
    fn a_non_finite_resample_is_an_error_rather_than_silence() {
        assert_eq!(peak(&[0.25, -0.5]).unwrap().to_bits(), 0.5_f64.to_bits());
        for sample in [f64::NAN, f64::INFINITY, f64::NEG_INFINITY] {
            assert!(peak(&[0.25, sample]).is_err(), "{sample}");
        }
    }
}
