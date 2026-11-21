use std::fs;
use std::io::{self, BufReader, Read, Write};
use std::path::Path;
use std::time::Instant;

use schemars::JsonSchema;
use serde::Serialize;

use crate::measure::loudness::{Absence, Reading};
use crate::notice::{Notice, Warning, WarningCode};
use crate::output::OutputFile;
use crate::policy::BasePolicy;
use crate::probe::{self, Report, SampleFormat};
use crate::subprocess::run_piped;

const FFMPEG: &str = "ffmpeg";
const BASE_BITS: u32 = 16;
pub(crate) const FILE: &str = "base.flac";

#[derive(Serialize, JsonSchema)]
pub(crate) struct Base {
    pub(crate) file: OutputFile,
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
    fn raw_format(self) -> &'static str {
        match self {
            Self::Int => "s32le",
            Self::Float => "f64le",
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

    let passthrough = matches!(input, Input::Int) && bits <= BASE_BITS && !resample;
    if !passthrough {
        filters.push("aresample=osf=s16:dither_method=triangular".to_owned());
        let from = match input {
            Input::Float => "float".to_owned(),
            Input::Int => format!("{bits}-bit"),
        };
        warnings.push(Notice::new(
            WarningCode::ResolutionReduced,
            format!(
                "{from} {rate} Hz to {BASE_BITS}-bit {} Hz",
                policy.sample_rate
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
        passthrough,
        filter,
        resampled,
        gain_db,
        seconds: started.elapsed().as_secs_f64(),
    };
    Ok((base, warnings))
}

// ffmpeg's SIMD rounds per CPU (arm64's NEON dither, amd64's LPC search); its C path is the same base on both
fn input_args(input: Input, rate: u32, channels: usize) -> Vec<String> {
    let layout = if channels == 1 { "mono" } else { "stereo" };
    [
        "-cpuflags",
        "0",
        "-nostdin",
        "-hide_banner",
        "-nostats",
        "-v",
        "error",
        "-f",
        input.raw_format(),
        "-ar",
        &rate.to_string(),
        "-ch_layout",
        layout,
        "-i",
        "pipe:0",
    ]
    .map(str::to_owned)
    .to_vec()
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

// A second decode costs less than a temp file of resampled f64, which an 8 h upload would run to 20 GB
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
        |stdout| {
            let mut reader = BufReader::with_capacity(1 << 20, stdout);
            let mut sample = [0_u8; 8];
            let mut peak = 0.0_f64;
            loop {
                match reader.read_exact(&mut sample) {
                    Ok(()) => peak = peak.max(f64::from_le_bytes(sample).abs()),
                    Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
                    Err(error) => return Err(error),
                }
            }
            Ok(peak)
        },
    )?;
    if peak > 0.0 {
        return Ok(Reading::Value {
            value: 20.0 * peak.log10(),
        });
    }
    Ok(Reading::absent(Absence::DigitalSilence))
}

// Stops at probe's count, so a short tail probe accepted never reaches the end-of-stream error behind it
fn feed(source: &Path, input: Input, frames: u64, out: &mut dyn Write) -> io::Result<()> {
    let Some(mut decoded) = probe::open(source, &mut Report::default())? else {
        return Err(io::Error::other("source no longer opens"));
    };
    let mut ints: Vec<i32> = Vec::new();
    let mut floats: Vec<f64> = Vec::new();
    let mut bytes: Vec<u8> = Vec::new();
    let mut fed = 0_u64;
    while fed < frames {
        crate::cancel::check()?;
        let Some(buffer) = decoded.next_buffer().map_err(io::Error::other)? else {
            return Err(io::Error::other(format!(
                "source ended at {fed} of {frames} frames"
            )));
        };
        fed += u64::try_from(buffer.frames()).unwrap_or(u64::MAX);
        bytes.clear();
        match input {
            Input::Int => {
                buffer.copy_to_vec_interleaved(&mut ints);
                for sample in &ints {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                }
            }
            Input::Float => {
                buffer.copy_to_vec_interleaved(&mut floats);
                for sample in &floats {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                }
            }
        }
        out.write_all(&bytes)?;
    }
    Ok(())
}
