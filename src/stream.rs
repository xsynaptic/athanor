mod mp4;

use std::fs;
use std::io;
use std::path::Path;
use std::time::Instant;

use schemars::JsonSchema;
use serde::Serialize;

use crate::measure::loudness::{Meter, Reading};
use crate::measure::{true_peak_chain, true_peak_reading};
use crate::output::OutputFile;
use crate::policy::StreamPolicy;
use crate::probe::{self, Report};
use crate::subprocess::{self, run_piped, run_reading};

const FFMPEG: &str = "ffmpeg";
const CODEC: &str = "opus";
// The reference decoder browsers ship, not ffmpeg's native default
const DECODER: &str = "libopus";
const FILE: &str = "stream.mp4";

#[derive(Serialize, JsonSchema)]
pub(crate) struct Stream {
    pub(crate) file: OutputFile,
    pub(crate) codec: &'static str,
    pub(crate) encoder: String,
    pub(crate) filter: String,
    pub(crate) bitrate_kbps: u32,
    pub(crate) average_kbps: f64,
    pub(crate) sample_rate: u32,
    pub(crate) channels: usize,
    pub(crate) input_frames: u64,
    pub(crate) encoder_delay: u32,
    pub(crate) valid_frames: u64,
    pub(crate) container: mp4::Facts,
    pub(crate) decoded: Decoded,
    pub(crate) seconds: Timings,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "StreamDecoded")]
pub(crate) struct Decoded {
    pub(crate) decoder: String,
    pub(crate) raw_frames: u64,
    pub(crate) integrated_lufs: Reading,
    pub(crate) sample_peak_dbfs: Reading,
    pub(crate) true_peak_dbtp: Reading,
    pub(crate) true_peak_analyzer: String,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "StreamTimings")]
pub(crate) struct Timings {
    pub(crate) encode: f64,
    pub(crate) measure: f64,
}

pub(crate) fn make(base: &Path, out: &Path, policy: &StreamPolicy) -> io::Result<Stream> {
    let started = Instant::now();
    let output = out.join(FILE);
    let partial = output.with_extension("mp4.partial");
    let (encoded, channels) = encode(base, &partial, policy)?;
    fs::rename(&partial, &output)?;
    let encode_seconds = started.elapsed().as_secs_f64();

    let started = Instant::now();
    let container = mp4::read(&output)?;
    let Some(pre_skip) = container.pre_skip else {
        return Err(io::Error::other("stream has no Opus pre-skip"));
    };
    let encoder_delay = u32::from(pre_skip);
    let rate = policy.sample_rate;
    check_edit_list(&container, rate, encoder_delay, encoded.valid_frames)?;
    let decoded = measure(&output, channels, encoder_delay, encoded.valid_frames, rate)?;
    let file = OutputFile::read(out, FILE)?;
    #[expect(
        clippy::cast_precision_loss,
        reason = "Byte and frame counts stay far below 2^52"
    )]
    let average_kbps =
        file.bytes as f64 * 8.0 / (encoded.valid_frames as f64 / f64::from(rate)) / 1000.0;
    Ok(Stream {
        file,
        codec: CODEC,
        encoder: format!("{}, libopus", subprocess::version(FFMPEG, "-version")),
        filter: encoded.filter,
        bitrate_kbps: policy.bitrate_kbps,
        average_kbps,
        sample_rate: rate,
        channels,
        input_frames: encoded.input_frames,
        encoder_delay,
        valid_frames: encoded.valid_frames,
        container,
        decoded,
        seconds: Timings {
            encode: encode_seconds,
            measure: started.elapsed().as_secs_f64(),
        },
    })
}

// A player trusts the edit list to cut the delay and padding, so one that disagrees with our own count fails the ingest
fn check_edit_list(container: &mp4::Facts, rate: u32, delay: u32, valid: u64) -> io::Result<()> {
    let [edit] = container.edit_list.as_slice() else {
        return Err(io::Error::other(format!(
            "stream has {} edits, not one",
            container.edit_list.len()
        )));
    };
    let agrees = container.media_timescale == rate
        && edit.media_time == i64::from(delay)
        && u128::from(edit.segment_duration) * u128::from(rate)
            == u128::from(valid) * u128::from(container.movie_timescale);
    if !agrees {
        return Err(io::Error::other(format!(
            "stream edit list {edit:?} at timescales {}/{} disagrees with delay {delay} and {valid} frames",
            container.movie_timescale, container.media_timescale
        )));
    }
    Ok(())
}

struct Encoded {
    filter: String,
    input_frames: u64,
    valid_frames: u64,
}

fn layout(channels: usize) -> &'static str {
    if channels == 1 {
        return "mono";
    }
    "stereo"
}

// The resampled frames are counted on a branch beside the encoder, so the edit list is checked against a figure the muxer did not write
fn encode(base: &Path, output: &Path, policy: &StreamPolicy) -> io::Result<(Encoded, usize)> {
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
    let filter = format!(
        "aformat=sample_fmts=flt,aresample={}:resampler=soxr:precision={}:cutoff={},aformat=sample_fmts=flt",
        policy.sample_rate, policy.soxr_precision, policy.soxr_cutoff
    );
    let args: Vec<String> = [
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
        layout(channels),
        "-i",
        "pipe:0",
        "-filter_complex",
        &format!(
            "[0:a]{filter},asplit=2[encode][count];[count]astats=measure_perchannel=none:measure_overall=Number_of_samples,anullsink"
        ),
        "-map",
        "[encode]",
        "-c:a",
        "libopus",
        "-b:a",
        &format!("{}k", policy.bitrate_kbps),
        "-vbr",
        "on",
        "-application",
        "audio",
        "-frame_duration",
        &policy.frame_ms.to_string(),
        "-compression_level",
        &policy.compression_level.to_string(),
        "-fflags",
        "+bitexact",
        "-flags:a",
        "+bitexact",
        "-movie_timescale",
        &policy.sample_rate.to_string(),
        "-movflags",
        "+faststart",
        "-f",
        "mp4",
        "-y",
        &output.to_string_lossy(),
    ]
    .map(str::to_owned)
    .to_vec();
    let mut input_frames = 0_u64;
    let ((), log) = run_piped(
        FFMPEG,
        &args,
        |stdin| {
            let mut samples: Vec<i16> = Vec::new();
            let mut bytes: Vec<u8> = Vec::new();
            while let Some(buffer) = source.next_buffer().map_err(io::Error::other)? {
                crate::cancel::check()?;
                buffer.copy_to_vec_interleaved(&mut samples);
                input_frames += (samples.len() / channels) as u64;
                bytes.clear();
                for sample in &samples {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                }
                stdin.write_all(&bytes)?;
            }
            Ok(())
        },
        |stdout| io::copy(stdout, &mut io::sink()).map(|_| ()),
    )?;
    let valid_frames = log
        .lines()
        .filter_map(|line| line.split("Number of samples:").nth(1))
        .next_back()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .ok_or_else(|| io::Error::other("astats reported no sample count"))?;
    Ok((
        Encoded {
            filter,
            input_frames,
            valid_frames,
        },
        channels,
    ))
}

// ffmpeg's own edit list handling trims the delay but keeps the end padding, so the raw decode is trimmed here
fn measure(
    stream: &Path,
    channels: usize,
    delay: u32,
    valid: u64,
    rate: u32,
) -> io::Result<Decoded> {
    let decode_args: Vec<String> = [
        "-nostdin",
        "-hide_banner",
        "-nostats",
        "-v",
        "error",
        "-ignore_editlist",
        "1",
        "-flags2",
        "+skip_manual",
        "-request_sample_fmt",
        "flt",
        "-c:a",
        DECODER,
        "-i",
        &stream.to_string_lossy(),
        "-f",
        "f32le",
        "pipe:1",
    ]
    .map(str::to_owned)
    .to_vec();
    let peak_args: Vec<String> = [
        "-nostdin",
        "-hide_banner",
        "-nostats",
        "-v",
        "info",
        "-f",
        "f32le",
        "-ar",
        &rate.to_string(),
        "-ch_layout",
        layout(channels),
        "-i",
        "pipe:0",
        "-af",
        &true_peak_chain(rate),
        "-f",
        "null",
        "-",
    ]
    .map(str::to_owned)
    .to_vec();
    let mut meter = Meter::new(channels, rate).map_err(io::Error::other)?;
    let first = u64::from(delay);
    let end = first + valid;
    let mut raw_frames = 0;
    let ((), log) = run_piped(
        FFMPEG,
        &peak_args,
        |peak_stdin| {
            let mut floats: Vec<f64> = Vec::new();
            let mut keep = |kept: &[u8]| {
                floats.clear();
                floats.extend(
                    kept.as_chunks::<4>()
                        .0
                        .iter()
                        .map(|bytes| f64::from(f32::from_le_bytes(*bytes))),
                );
                meter.add(&floats).map_err(io::Error::other)?;
                peak_stdin.write_all(kept)
            };
            let (frames, _) = run_reading(FFMPEG, &decode_args, |decoded| {
                trim(decoded, channels * 4, first..end, &mut keep)
            })?;
            raw_frames = frames;
            Ok(())
        },
        |stdout| io::copy(stdout, &mut io::sink()).map(|_| ()),
    )?;
    if raw_frames < end {
        return Err(io::Error::other(format!(
            "stream decoded to {raw_frames} frames, short of the {end} its delay and count need"
        )));
    }
    let ffmpeg = subprocess::version(FFMPEG, "-version");
    let loudness = meter.finish(true_peak_reading(&log), format!("{ffmpeg}, soxr 8x"));
    Ok(Decoded {
        decoder: format!("{ffmpeg}, {DECODER}"),
        raw_frames,
        integrated_lufs: loudness.integrated_lufs,
        sample_peak_dbfs: loudness.sample_peak_dbfs,
        true_peak_dbtp: loudness.true_peak_dbtp,
        true_peak_analyzer: loudness.true_peak_analyzer,
    })
}

fn trim(
    reader: &mut dyn io::Read,
    frame_bytes: usize,
    range: std::ops::Range<u64>,
    keep: &mut dyn FnMut(&[u8]) -> io::Result<()>,
) -> io::Result<u64> {
    let mut chunk = vec![0_u8; frame_bytes * 4096];
    let mut filled = 0;
    let mut seen = 0_u64;
    loop {
        let read = reader.read(chunk.get_mut(filled..).unwrap_or_default())?;
        filled += read;
        let whole = filled / frame_bytes * frame_bytes;
        let frames = (whole / frame_bytes) as u64;
        let from = range.start.saturating_sub(seen).min(frames);
        let to = range.end.saturating_sub(seen).min(frames);
        let span = usize::try_from(from).unwrap_or(0) * frame_bytes
            ..usize::try_from(to).unwrap_or(0) * frame_bytes;
        keep(chunk.get(span).unwrap_or_default())?;
        seen += frames;
        chunk.copy_within(whole..filled, 0);
        filled -= whole;
        if read == 0 {
            return Ok(seen);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn facts(media_time: i64, segment_duration: u64) -> mp4::Facts {
        mp4::Facts {
            movie_timescale: 48_000,
            media_timescale: 48_000,
            edit_list: vec![mp4::Edit {
                segment_duration,
                media_time,
            }],
            ..mp4::Facts::default()
        }
    }

    #[test]
    fn an_edit_list_off_by_one_frame_is_an_error() {
        assert!(check_edit_list(&facts(312, 72_000), 48_000, 312, 72_000).is_ok());
        assert!(check_edit_list(&facts(312, 72_001), 48_000, 312, 72_000).is_err());
        assert!(check_edit_list(&facts(311, 72_000), 48_000, 312, 72_000).is_err());
        assert!(check_edit_list(&mp4::Facts::default(), 48_000, 312, 72_000).is_err());
    }
}
