use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::path::Path;
use std::time::Instant;

use schemars::JsonSchema;
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::base;
use crate::caller;
use crate::decode::{self, Halt, Header, Samples, Source};
pub use crate::decode::{SampleFormat, Stop, Unopened};
use crate::measure::loudness::{Absence, Reading};
use crate::notice::{Notice, Refusal, RefusalCode, Warning, WarningCode};
use crate::output::hex;
use crate::policy::{BasePolicy, DecodeBudget, Policy};

const MIN_SAMPLE_RATE: u32 = 44_100;
const MAX_SAMPLE_RATE: u32 = 192_000;
const MIN_BITS: u32 = 16;
const MAX_CHANNELS: usize = 2;
const MAX_SECONDS: u64 = 12 * 3600;
const MAX_BYTES: u64 = 4 << 30;
// A float file holding unscaled 32-bit integers peaks at +187 dBFS and converts fine, so the limit sits just above that
const MAX_PEAK_DBFS: f64 = 200.0;

// What the upload is, as read; `classify` alone turns these facts into a verdict
#[derive(Serialize, JsonSchema, Default, Clone, Debug)]
pub struct Report {
    pub bytes: u64,
    pub marker: String,
    pub unopened: Option<Unopened>,
    pub container: Option<&'static str>,
    pub codec: Option<String>,
    pub sample_rate: Option<u32>,
    pub channels: Option<usize>,
    pub bits_per_sample: Option<u32>,
    pub sample_format: Option<SampleFormat>,
    pub claimed_frames: Option<u64>,
    pub decoded_frames: u64,
    pub md5: Md5,
    // Each sample little-endian as decoded: integers at the top of an `i32`, floats at their own width
    pub pcm_sha256: Option<String>,
    pub stopped_by: Option<Stop>,
    // This stays out of the manifest because callers pin its schema
    #[serde(skip)]
    #[schemars(skip)]
    pub(crate) over_read_limit: bool,
    // Bytes past the last whole FLAC frame; a cut frame leaves some, a clean short tail none
    pub trailing_bytes: Option<u64>,
    pub peak_dbfs: Option<Reading>,
    // The header can claim 16 bits while the samples use more, so this is read from the samples
    #[serde(skip)]
    #[schemars(skip)]
    pub(crate) exceeds_16_bits: bool,
    pub decode_seconds: f64,
    pub decode_cpu_seconds: f64,
}

#[derive(Serialize, JsonSchema, Default, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum Md5 {
    Match,
    Mismatch,
    // A FLAC whose STREAMINFO digest is unset
    Absent,
    #[default]
    NotApplicable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Verdict {
    Accepted { warnings: Vec<Warning> },
    Refused { refusal: Refusal },
}

#[derive(Debug)]
pub struct Probed {
    pub report: Report,
    pub verdict: Verdict,
}

/// # Errors
/// The caller's when the upload is missing or not a regular file, the host's when reading it fails; a refusal is a verdict, not an error
pub fn probe(path: &Path, policy: &Policy) -> io::Result<Probed> {
    let mut upload = Source::of(caller::open_regular(path)?)?;
    let mut report = Report {
        bytes: upload.length(),
        marker: read_marker(&mut upload)?,
        ..Report::default()
    };
    if report.bytes > MAX_BYTES {
        let verdict = classify(&report, &policy.base);
        return Ok(Probed { report, verdict });
    }
    let started = Instant::now();
    decode(path, &mut report, &policy.decode_budget)?;
    report.decode_seconds = started.elapsed().as_secs_f64();
    let verdict = classify(&report, &policy.base);
    Ok(Probed { report, verdict })
}

fn read_marker(file: &mut impl Read) -> io::Result<String> {
    let mut head = [0_u8; 4];
    let read = file.read(&mut head)?;
    Ok(head
        .iter()
        .take(read)
        .flat_map(|byte| std::ascii::escape_default(*byte))
        .map(char::from)
        .collect())
}

fn record(report: &mut Report, header: Header) {
    report.container = header.container;
    report.codec = header.codec;
    report.sample_rate = header.sample_rate;
    report.channels = header.channels;
    report.bits_per_sample = header.bits_per_sample;
    report.claimed_frames = header.claimed_frames;
}

#[derive(Default)]
struct Pcm {
    hasher: Sha256,
    bytes: Vec<u8>,
    peak: f64,
    exceeds_16_bits: bool,
    non_finite: bool,
}

impl Pcm {
    fn add(&mut self, format: SampleFormat, samples: &Samples<'_>) {
        self.bytes.clear();
        match samples {
            Samples::Int(ints) => {
                for sample in *ints {
                    self.bytes.extend_from_slice(&sample.to_le_bytes());
                    self.peak = self.peak.max(f64::from(*sample).abs() / 2_147_483_648.0);
                    self.exceeds_16_bits |= sample & 0xffff != 0;
                }
            }
            Samples::Float(floats) => {
                for sample in *floats {
                    self.add_float(format, *sample);
                }
            }
        }
        self.hasher.update(&self.bytes);
    }

    fn add_float(&mut self, format: SampleFormat, sample: f64) {
        if format == SampleFormat::F32 {
            #[expect(
                clippy::cast_possible_truncation,
                reason = "An F32 sample widened exactly, so this gives it back"
            )]
            let single = sample as f32;
            self.bytes.extend_from_slice(&single.to_le_bytes());
        } else {
            self.bytes.extend_from_slice(&sample.to_le_bytes());
        }
        self.peak = self.peak.max(sample.abs());
        self.non_finite |= !sample.is_finite();
    }
}

fn decode(path: &Path, report: &mut Report, budget: &DecodeBudget) -> io::Result<()> {
    let opened = decode::open(path, Some(*budget))?;
    record(report, opened.header);
    let mut decoder = match opened.decoder {
        Ok(decoder) => decoder,
        Err(unopened) => {
            report.unopened = Some(unopened);
            return Ok(());
        }
    };
    if header_refusal(report).is_some() {
        return Ok(());
    }
    let frame_limit = frame_limit(report.sample_rate.unwrap_or(MAX_SAMPLE_RATE));
    let mut pcm = Pcm::default();
    loop {
        let chunk = match decoder.next() {
            Ok(Some(chunk)) => chunk,
            Ok(None) => break,
            Err(Halt::Stopped(stop)) => {
                report.stopped_by = Some(stop);
                break;
            }
            Err(Halt::ReadLimit) => {
                report.over_read_limit = true;
                report.stopped_by = Some(Stop::DecodeError {
                    detail: decode::over_read_limit(),
                });
                break;
            }
            Err(Halt::Failed(error)) => return Err(error),
        };
        report.sample_rate = Some(chunk.spec.rate);
        report.channels = Some(chunk.spec.channels);
        report.decoded_frames += chunk.frames;
        report.sample_format = Some(chunk.format);
        pcm.add(chunk.format, &chunk.samples);
        if pcm.non_finite {
            report.stopped_by = Some(Stop::NonFiniteSample);
            break;
        }
        if report.decoded_frames > frame_limit {
            report.stopped_by = Some(Stop::FrameLimit);
            break;
        }
    }
    report.decode_cpu_seconds = decoder.cpu_seconds();

    // A decoder that panicked is in no state to verify anything
    if matches!(report.stopped_by, Some(Stop::Panicked { .. })) {
        return Ok(());
    }
    let is_flac = decoder.is_flac();
    let finished = match decoder.finish() {
        Ok(finished) => finished,
        Err(Halt::Stopped(stop)) => {
            report.stopped_by = Some(stop);
            return Ok(());
        }
        Err(halt @ (Halt::Failed(_) | Halt::ReadLimit)) => return Err(halt.into()),
    };
    let cut_short =
        report.over_read_limit || report.stopped_by.as_ref().is_some_and(Stop::is_the_tool_s);
    report.md5 = match finished.md5 {
        Some(true) => Md5::Match,
        Some(false) if cut_short => Md5::NotApplicable,
        Some(false) => Md5::Mismatch,
        None if is_flac => Md5::Absent,
        None => Md5::NotApplicable,
    };
    report.exceeds_16_bits = pcm.exceeds_16_bits;
    report.pcm_sha256 = Some(hex(&pcm.hasher.finalize()));
    // A non-finite sample leaves no peak to report, and an infinite one would not serialize
    if !pcm.non_finite {
        report.peak_dbfs = Some(if pcm.peak > 0.0 {
            Reading::Value {
                value: 20.0 * pcm.peak.log10(),
            }
        } else {
            Reading::Absent {
                reason: Absence::DigitalSilence,
            }
        });
    }
    if report.container == Some("flac") {
        report.trailing_bytes = flac_frames_offset(&mut BufReader::new(Source::open(path)?))?
            .map(|offset| report.bytes.saturating_sub(offset + finished.packet_bytes));
    }
    Ok(())
}

// Symphonia keeps the first frame's offset private, so the metadata blocks are walked here
fn flac_frames_offset(file: &mut (impl Read + Seek)) -> io::Result<Option<u64>> {
    let mut offset = decode::past_id3v2(file)?;
    file.seek(SeekFrom::Start(offset))?;
    let mut marker = [0_u8; 4];
    if !filled(file, &mut marker)? || marker != *b"fLaC" {
        return Ok(None);
    }
    offset += 4;
    let mut block = [0_u8; 4];
    loop {
        file.seek(SeekFrom::Start(offset))?;
        if !filled(file, &mut block)? {
            return Ok(None);
        }
        let [flags, length @ ..] = block;
        offset += 4 + u64::from(u32::from_be_bytes([0, length[0], length[1], length[2]]));
        if flags & 0x80 != 0 {
            return Ok(Some(offset));
        }
    }
}

fn filled(file: &mut impl Read, buffer: &mut [u8]) -> io::Result<bool> {
    match file.read_exact(buffer) {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => Ok(false),
        Err(error) => Err(error),
    }
}

fn classify(report: &Report, policy: &BasePolicy) -> Verdict {
    if let Some(refusal) = refusal(report, policy) {
        return Verdict::Refused { refusal };
    }
    let mut warnings = Vec::new();
    if report.channels == Some(1) {
        warnings.push(Notice::new(WarningCode::Mono, "1 channel"));
    }
    if report.md5 == Md5::Absent {
        warnings.push(Notice::new(WarningCode::ChecksumAbsent, "FLAC MD5 unset"));
    }
    if let Some(missing) = tolerated_tail(report) {
        warnings.push(Notice::new(
            WarningCode::TruncatedTail,
            format!(
                "{missing} of {} frames missing",
                report.decoded_frames + missing
            ),
        ));
    }
    Verdict::Accepted { warnings }
}

// Unfinalized libFLAC encodes claim more samples than they hold yet end on a whole frame, with no MD5 to contradict them
fn tolerated_tail(report: &Report) -> Option<u64> {
    let rate = u64::from(report.sample_rate?);
    let missing = report.claimed_frames?.checked_sub(report.decoded_frames)?;
    let tolerated = report.container == Some("flac")
        && report.md5 == Md5::Absent
        && matches!(report.stopped_by, Some(Stop::EndOfFile { .. }))
        && report.trailing_bytes == Some(0)
        && missing > 0
        && missing < rate
        && report.decoded_frames > 0;
    tolerated.then_some(missing)
}

fn frame_limit(rate: u32) -> u64 {
    u64::from(rate) * MAX_SECONDS
}

// Rate, channels and depth are fixed when the decoder opens; a length claim can only refuse, and the decoded count still stops a file that claims too little
fn header_refusal(report: &Report) -> Option<Refusal> {
    if let Some(refused) = format_refusal(report) {
        return Some(refused);
    }
    let limit = frame_limit(report.sample_rate?);
    let claimed = report.claimed_frames.filter(|claimed| *claimed > limit)?;
    Some(Notice::new(
        RefusalCode::TooLong,
        format!("claims {claimed} frames, over {MAX_SECONDS} s"),
    ))
}

fn format_refusal(report: &Report) -> Option<Refusal> {
    if let Some(channels) = report.channels
        && channels > MAX_CHANNELS
    {
        return Some(Notice::new(
            RefusalCode::TooManyChannels,
            format!("{channels}"),
        ));
    }
    if let Some(rate) = report.sample_rate {
        if rate < MIN_SAMPLE_RATE {
            return Some(Notice::new(
                RefusalCode::SampleRateTooLow,
                format!("{rate} Hz"),
            ));
        }
        if rate > MAX_SAMPLE_RATE {
            return Some(Notice::new(
                RefusalCode::SampleRateTooHigh,
                format!("{rate} Hz"),
            ));
        }
    }
    let float = matches!(
        report.sample_format,
        Some(SampleFormat::F32 | SampleFormat::F64)
    );
    if !float
        && let Some(bits) = report.bits_per_sample
        && bits < MIN_BITS
    {
        return Some(Notice::new(
            RefusalCode::BitDepthTooLow,
            format!("{bits} bits"),
        ));
    }
    None
}

fn unopened_refusal(unopened: &Unopened, report: &Report) -> Refusal {
    match unopened {
        Unopened::LossyCodec => Notice::new(
            RefusalCode::LossyCodec,
            report.codec.clone().unwrap_or_default(),
        ),
        Unopened::UnknownFormat { detail } | Unopened::NoDecoder { detail } => {
            Notice::new(RefusalCode::UnsupportedFormat, detail.clone())
        }
        Unopened::Panicked { detail } => {
            Notice::new(RefusalCode::Corrupt, format!("decoder panicked: {detail}"))
        }
        Unopened::NoAudioTrack => Notice::new(RefusalCode::UnsupportedFormat, "no audio track"),
        Unopened::NoCodecParameters => {
            Notice::new(RefusalCode::UnsupportedFormat, "no audio codec parameters")
        }
    }
}

fn stop_refusal(stop: &Stop, report: &Report) -> Refusal {
    match stop {
        Stop::FrameLimit => Notice::new(RefusalCode::TooLong, format!("over {MAX_SECONDS} s")),
        Stop::DecodeBudget => Notice::new(
            RefusalCode::DecodeTooSlow,
            format!(
                "{:.1} s of CPU for {} frames",
                report.decode_cpu_seconds, report.decoded_frames
            ),
        ),
        Stop::EndOfFile { detail } => Notice::new(RefusalCode::Truncated, detail.clone()),
        Stop::NonFiniteSample => Notice::new(RefusalCode::Corrupt, "non-finite float sample"),
        Stop::DecodeError { detail } if report.over_read_limit => {
            Notice::new(RefusalCode::UnsupportedFormat, detail.clone())
        }
        Stop::DecodeError { detail } => Notice::new(RefusalCode::Corrupt, detail.clone()),
        Stop::Panicked { detail } => {
            Notice::new(RefusalCode::Corrupt, format!("decoder panicked: {detail}"))
        }
    }
}

fn refusal(report: &Report, policy: &BasePolicy) -> Option<Refusal> {
    if report.bytes > MAX_BYTES {
        return Some(Notice::new(
            RefusalCode::TooLarge,
            format!("{} bytes", report.bytes),
        ));
    }
    if let Some(unopened) = &report.unopened {
        return Some(unopened_refusal(unopened, report));
    }
    if let Some(refused) = header_refusal(report) {
        return Some(refused);
    }
    let tolerated_tail = tolerated_tail(report).is_some();
    if let Some(stop) = &report.stopped_by
        && !tolerated_tail
    {
        return Some(stop_refusal(stop, report));
    }
    // After the stops, since an MD5 over a file that ended early always mismatches
    if report.md5 == Md5::Mismatch {
        return Some(Notice::new(RefusalCode::Corrupt, "FLAC MD5 mismatch"));
    }
    if let Some(claimed) = report.claimed_frames
        && report.decoded_frames < claimed
        && !tolerated_tail
    {
        let detail = format!("decoded {} of {claimed} frames", report.decoded_frames);
        if report.md5 == Md5::NotApplicable {
            return Some(Notice::new(RefusalCode::Truncated, detail));
        }
        // Symphonia's FLAC reader resyncs past a frame whose CRC fails, so a short count is damage
        return Some(Notice::new(RefusalCode::Corrupt, detail));
    }
    if report.decoded_frames == 0 {
        return Some(Notice::new(RefusalCode::Empty, "no decoded frames"));
    }
    if let Some(peak) = report.peak_dbfs.and_then(Reading::value)
        && peak > MAX_PEAK_DBFS
    {
        return Some(Notice::new(
            RefusalCode::Corrupt,
            format!("peak of {peak:+.0} dBFS"),
        ));
    }
    empty_base_refusal(report, policy)
}

fn empty_base_refusal(report: &Report, policy: &BasePolicy) -> Option<Refusal> {
    let rate = report.sample_rate?;
    if base::keeps_a_frame(report.decoded_frames, rate, policy) {
        return None;
    }
    Some(Notice::new(
        RefusalCode::Empty,
        format!(
            "{} frames at {rate} Hz leave none at {} Hz",
            report.decoded_frames, policy.sample_rate
        ),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::DEFAULT;

    const RATE: u32 = 44_100;

    type Expected = Result<&'static [WarningCode], RefusalCode>;

    fn accepted() -> Report {
        Report {
            bytes: 1 << 20,
            container: Some("flac"),
            sample_rate: Some(RATE),
            channels: Some(2),
            bits_per_sample: Some(16),
            sample_format: Some(SampleFormat::Int),
            claimed_frames: Some(u64::from(RATE)),
            decoded_frames: u64::from(RATE),
            md5: Md5::Match,
            trailing_bytes: Some(0),
            ..Report::default()
        }
    }

    fn end_of_file() -> Stop {
        Stop::EndOfFile {
            detail: "io: UnexpectedEof: end of stream".to_owned(),
        }
    }

    fn decode_error() -> Stop {
        Stop::DecodeError {
            detail: "malformed stream".to_owned(),
        }
    }

    // A whole-frame short tail with its MD5 unset, as an unfinalized libFLAC encode leaves it
    fn short_tail() -> Report {
        Report {
            claimed_frames: Some(u64::from(RATE) + 2_000),
            md5: Md5::Absent,
            stopped_by: Some(end_of_file()),
            ..accepted()
        }
    }

    #[expect(clippy::too_many_lines, reason = "One table, a case to a row")]
    fn cases() -> Vec<(&'static str, Report, Expected)> {
        use RefusalCode::{
            BitDepthTooLow, Corrupt, DecodeTooSlow, Empty, LossyCodec, SampleRateTooHigh,
            SampleRateTooLow, TooLarge, TooLong, TooManyChannels, Truncated, UnsupportedFormat,
        };
        use WarningCode::{ChecksumAbsent, Mono, TruncatedTail};
        vec![
            ("accepted", accepted(), Ok(&[])),
            (
                "too large before anything else",
                Report {
                    bytes: MAX_BYTES + 1,
                    unopened: Some(Unopened::LossyCodec),
                    sample_rate: Some(8_000),
                    ..accepted()
                },
                Err(TooLarge),
            ),
            (
                "exactly the size cap",
                Report {
                    bytes: MAX_BYTES,
                    ..accepted()
                },
                Ok(&[]),
            ),
            (
                "unknown format",
                Report {
                    unopened: Some(Unopened::UnknownFormat {
                        detail: "no suitable reader".to_owned(),
                    }),
                    ..Report::default()
                },
                Err(UnsupportedFormat),
            ),
            (
                "no audio track",
                Report {
                    unopened: Some(Unopened::NoAudioTrack),
                    ..Report::default()
                },
                Err(UnsupportedFormat),
            ),
            (
                "no codec parameters",
                Report {
                    unopened: Some(Unopened::NoCodecParameters),
                    ..Report::default()
                },
                Err(UnsupportedFormat),
            ),
            (
                "no decoder",
                Report {
                    unopened: Some(Unopened::NoDecoder {
                        detail: "unsupported codec".to_owned(),
                    }),
                    ..Report::default()
                },
                Err(UnsupportedFormat),
            ),
            (
                "a reader that panicked",
                Report {
                    unopened: Some(Unopened::Panicked {
                        detail: "attempt to multiply with overflow".to_owned(),
                    }),
                    ..Report::default()
                },
                Err(Corrupt),
            ),
            (
                "lossy codec before its format",
                Report {
                    unopened: Some(Unopened::LossyCodec),
                    sample_rate: Some(8_000),
                    channels: Some(6),
                    ..accepted()
                },
                Err(LossyCodec),
            ),
            (
                "channels before rate",
                Report {
                    channels: Some(3),
                    sample_rate: Some(8_000),
                    ..accepted()
                },
                Err(TooManyChannels),
            ),
            (
                "rate too low before depth",
                Report {
                    sample_rate: Some(RATE - 1),
                    bits_per_sample: Some(8),
                    ..accepted()
                },
                Err(SampleRateTooLow),
            ),
            (
                "rate too high",
                Report {
                    sample_rate: Some(MAX_SAMPLE_RATE + 1),
                    ..accepted()
                },
                Err(SampleRateTooHigh),
            ),
            (
                "the highest rate",
                Report {
                    sample_rate: Some(MAX_SAMPLE_RATE),
                    ..accepted()
                },
                Ok(&[]),
            ),
            (
                "depth too low",
                Report {
                    bits_per_sample: Some(8),
                    ..accepted()
                },
                Err(BitDepthTooLow),
            ),
            (
                "depth too low before a decode stop",
                Report {
                    bits_per_sample: Some(8),
                    stopped_by: Some(decode_error()),
                    ..accepted()
                },
                Err(BitDepthTooLow),
            ),
            (
                "depth unknown until the decode",
                Report {
                    bits_per_sample: Some(8),
                    sample_format: None,
                    ..accepted()
                },
                Err(BitDepthTooLow),
            ),
            (
                "float ignores its stated depth",
                Report {
                    bits_per_sample: Some(8),
                    sample_format: Some(SampleFormat::F32),
                    ..accepted()
                },
                Ok(&[]),
            ),
            (
                "a claim over the length cap before any decode",
                Report {
                    claimed_frames: Some(frame_limit(RATE) + 1),
                    decoded_frames: 0,
                    md5: Md5::NotApplicable,
                    ..accepted()
                },
                Err(TooLong),
            ),
            (
                "exactly the length cap",
                Report {
                    claimed_frames: Some(frame_limit(RATE)),
                    decoded_frames: frame_limit(RATE),
                    ..accepted()
                },
                Ok(&[]),
            ),
            (
                "depth too low before a claim over the length cap",
                Report {
                    bits_per_sample: Some(8),
                    claimed_frames: Some(frame_limit(RATE) + 1),
                    ..accepted()
                },
                Err(BitDepthTooLow),
            ),
            (
                "frame limit",
                Report {
                    stopped_by: Some(Stop::FrameLimit),
                    ..accepted()
                },
                Err(TooLong),
            ),
            (
                "decode budget",
                Report {
                    stopped_by: Some(Stop::DecodeBudget),
                    ..accepted()
                },
                Err(DecodeTooSlow),
            ),
            (
                "end of file",
                Report {
                    stopped_by: Some(end_of_file()),
                    decoded_frames: 1_000,
                    ..accepted()
                },
                Err(Truncated),
            ),
            (
                "non-finite sample",
                Report {
                    stopped_by: Some(Stop::NonFiniteSample),
                    sample_format: Some(SampleFormat::F32),
                    ..accepted()
                },
                Err(Corrupt),
            ),
            (
                "decode error",
                Report {
                    stopped_by: Some(decode_error()),
                    ..accepted()
                },
                Err(Corrupt),
            ),
            (
                "a read past the limit",
                Report {
                    stopped_by: Some(decode_error()),
                    over_read_limit: true,
                    ..accepted()
                },
                Err(UnsupportedFormat),
            ),
            (
                "a decoder that panicked",
                Report {
                    stopped_by: Some(Stop::Panicked {
                        detail: "index out of bounds".to_owned(),
                    }),
                    decoded_frames: 1_000,
                    ..accepted()
                },
                Err(Corrupt),
            ),
            (
                "a stop before the MD5 it cut short",
                Report {
                    stopped_by: Some(end_of_file()),
                    md5: Md5::Mismatch,
                    decoded_frames: 1_000,
                    ..accepted()
                },
                Err(Truncated),
            ),
            (
                "MD5 mismatch",
                Report {
                    md5: Md5::Mismatch,
                    ..accepted()
                },
                Err(Corrupt),
            ),
            (
                "short count without a checksum",
                Report {
                    container: Some("wav"),
                    md5: Md5::NotApplicable,
                    decoded_frames: 1_000,
                    ..accepted()
                },
                Err(Truncated),
            ),
            (
                "short count under a checksum",
                Report {
                    decoded_frames: 1_000,
                    ..accepted()
                },
                Err(Corrupt),
            ),
            (
                "short count under an unset checksum",
                Report {
                    md5: Md5::Absent,
                    decoded_frames: 1_000,
                    ..accepted()
                },
                Err(Corrupt),
            ),
            (
                "nothing decoded",
                Report {
                    claimed_frames: None,
                    decoded_frames: 0,
                    ..accepted()
                },
                Err(Empty),
            ),
            (
                "nothing claimed and nothing decoded",
                Report {
                    claimed_frames: Some(0),
                    decoded_frames: 0,
                    ..accepted()
                },
                Err(Empty),
            ),
            (
                "a peak no gain can save",
                Report {
                    peak_dbfs: Some(Reading::Value { value: 200.1 }),
                    sample_format: Some(SampleFormat::F64),
                    ..accepted()
                },
                Err(Corrupt),
            ),
            (
                "the highest peak",
                Report {
                    peak_dbfs: Some(Reading::Value { value: 200.0 }),
                    sample_format: Some(SampleFormat::F64),
                    ..accepted()
                },
                Ok(&[]),
            ),
            (
                "too few frames to leave one in the base",
                Report {
                    sample_rate: Some(MAX_SAMPLE_RATE),
                    claimed_frames: Some(2),
                    decoded_frames: 2,
                    ..accepted()
                },
                Err(Empty),
            ),
            (
                "just enough frames to leave one in the base",
                Report {
                    sample_rate: Some(MAX_SAMPLE_RATE),
                    claimed_frames: Some(3),
                    decoded_frames: 3,
                    ..accepted()
                },
                Ok(&[]),
            ),
            (
                "more decoded than claimed",
                Report {
                    claimed_frames: Some(1_000),
                    ..accepted()
                },
                Ok(&[]),
            ),
            (
                "short tail",
                short_tail(),
                Ok(&[ChecksumAbsent, TruncatedTail]),
            ),
            (
                "short tail in mono",
                Report {
                    channels: Some(1),
                    ..short_tail()
                },
                Ok(&[Mono, ChecksumAbsent, TruncatedTail]),
            ),
            (
                "short tail ending in a cut frame",
                Report {
                    trailing_bytes: Some(1),
                    ..short_tail()
                },
                Err(Truncated),
            ),
            (
                "short tail under a checksum",
                Report {
                    md5: Md5::Match,
                    ..short_tail()
                },
                Err(Truncated),
            ),
            (
                "short tail of a second or more",
                Report {
                    claimed_frames: Some(2 * u64::from(RATE)),
                    ..short_tail()
                },
                Err(Truncated),
            ),
            (
                "short tail outside FLAC",
                Report {
                    container: Some("wav"),
                    ..short_tail()
                },
                Err(Truncated),
            ),
            (
                "short tail stopped by a decode error",
                Report {
                    stopped_by: Some(decode_error()),
                    ..short_tail()
                },
                Err(Corrupt),
            ),
            (
                "short tail with nothing decoded",
                Report {
                    decoded_frames: 0,
                    claimed_frames: Some(1_000),
                    ..short_tail()
                },
                Err(Truncated),
            ),
            (
                "mono",
                Report {
                    channels: Some(1),
                    ..accepted()
                },
                Ok(&[Mono]),
            ),
            (
                "checksum absent",
                Report {
                    md5: Md5::Absent,
                    ..accepted()
                },
                Ok(&[ChecksumAbsent]),
            ),
            (
                "mono with its checksum absent",
                Report {
                    channels: Some(1),
                    md5: Md5::Absent,
                    ..accepted()
                },
                Ok(&[Mono, ChecksumAbsent]),
            ),
            (
                "no warnings on a refusal",
                Report {
                    channels: Some(1),
                    md5: Md5::Absent,
                    stopped_by: Some(decode_error()),
                    ..accepted()
                },
                Err(Corrupt),
            ),
        ]
    }

    struct FailsFrom {
        bytes: io::Cursor<Vec<u8>>,
        at: u64,
    }

    impl Read for FailsFrom {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.bytes.position() >= self.at {
                return Err(io::ErrorKind::ConnectionReset.into());
            }
            self.bytes.read(buffer)
        }
    }

    impl Seek for FailsFrom {
        fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
            self.bytes.seek(to)
        }
    }

    // `None` refuses a short tail that would pass, so a failed read must not return it
    #[test]
    fn the_metadata_walk_tells_a_failed_read_from_the_end() {
        let flac = fixture_gen::build("flac-s16.flac").unwrap().bytes;
        for at in [0, 4] {
            let bytes = io::Cursor::new(flac.clone());
            let walked = flac_frames_offset(&mut FailsFrom { bytes, at });
            assert_eq!(
                walked.map_err(|error| error.kind()),
                Err(io::ErrorKind::ConnectionReset),
                "{at}"
            );
        }
        for length in [0, 3, 6] {
            let walked = flac_frames_offset(&mut io::Cursor::new(flac[..length].to_vec()));
            assert_eq!(walked.unwrap(), None, "{length}");
        }
        let walked = flac_frames_offset(&mut io::Cursor::new(flac));
        assert!(walked.unwrap().is_some());
    }

    #[test]
    fn classify_gives_each_report_its_code_in_rule_order() {
        for (name, report, expected) in cases() {
            let outcome = match classify(&report, &DEFAULT.base) {
                Verdict::Accepted { warnings } => Ok(warnings
                    .iter()
                    .map(|warning| warning.code)
                    .collect::<Vec<_>>()),
                Verdict::Refused { refusal } => Err(refusal.code),
            };
            assert_eq!(outcome, expected.map(<[WarningCode]>::to_vec), "{name}");
        }
    }

    // No wildcard, so a new code fails to compile until the walk names it; declaration order, as the schema lists them
    fn next_refusal(code: RefusalCode) -> Option<RefusalCode> {
        use RefusalCode::{
            BitDepthTooLow, Corrupt, DecodeTooSlow, Empty, LossyCodec, SampleRateTooHigh,
            SampleRateTooLow, TooLarge, TooLong, TooManyChannels, Truncated, UnsupportedFormat,
        };
        match code {
            TooLarge => Some(UnsupportedFormat),
            UnsupportedFormat => Some(LossyCodec),
            LossyCodec => Some(TooManyChannels),
            TooManyChannels => Some(SampleRateTooLow),
            SampleRateTooLow => Some(SampleRateTooHigh),
            SampleRateTooHigh => Some(BitDepthTooLow),
            BitDepthTooLow => Some(TooLong),
            TooLong => Some(DecodeTooSlow),
            DecodeTooSlow => Some(Truncated),
            Truncated => Some(Corrupt),
            Corrupt => Some(Empty),
            Empty => None,
        }
    }

    fn next_warning(code: WarningCode) -> Option<WarningCode> {
        use WarningCode::{
            ChecksumAbsent, Clipping, GainReduced, Mono, NearSilent, ResolutionReduced,
            TruncatedTail,
        };
        match code {
            Mono => Some(ChecksumAbsent),
            ChecksumAbsent => Some(TruncatedTail),
            TruncatedTail => Some(GainReduced),
            GainReduced => Some(ResolutionReduced),
            ResolutionReduced => Some(Clipping),
            Clipping => Some(NearSilent),
            NearSilent => None,
        }
    }

    fn classify_gives(code: WarningCode) -> bool {
        use WarningCode::{
            ChecksumAbsent, Clipping, GainReduced, Mono, NearSilent, ResolutionReduced,
            TruncatedTail,
        };
        match code {
            Mono | ChecksumAbsent | TruncatedTail => true,
            GainReduced | ResolutionReduced | Clipping | NearSilent => false,
        }
    }

    // The schema lists every variant, so one the walk skips fails here by name
    fn every<Code>(first: Code, next: fn(Code) -> Option<Code>) -> Vec<Code>
    where
        Code: Copy + PartialEq + std::fmt::Debug + Serialize + JsonSchema,
    {
        let mut codes = vec![first];
        while let Some(code) = codes.last().copied().and_then(next) {
            assert!(!codes.contains(&code), "{code:?} twice in the walk");
            codes.push(code);
        }
        assert_eq!(
            Some(serde_json::to_value(&codes).unwrap()),
            schemars::schema_for!(Code).get("enum").cloned()
        );
        codes
    }

    // A code classify can give but the table never reaches would ship untested
    #[test]
    fn the_table_covers_every_classified_code() {
        let mut refusals = Vec::new();
        let mut warnings = Vec::new();
        for (_, _, expected) in cases() {
            match expected {
                Ok(codes) => warnings.extend_from_slice(codes),
                Err(code) => refusals.push(code),
            }
        }
        for code in every(RefusalCode::TooLarge, next_refusal) {
            assert!(refusals.contains(&code), "{code:?}");
        }
        for code in every(WarningCode::Mono, next_warning) {
            if classify_gives(code) {
                assert!(warnings.contains(&code), "{code:?}");
            }
        }
    }
}
