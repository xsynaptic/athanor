use std::any::Any;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;
use std::time::Instant;

use rustix::time::{ClockId, clock_gettime};
use schemars::JsonSchema;
use serde::Serialize;
use sha2::{Digest, Sha256};
use symphonia::core::audio::{Channels, GenericAudioBufferRef};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::well_known::{
    CODEC_ID_AAC, CODEC_ID_AC3, CODEC_ID_ADPCM_G722, CODEC_ID_ADPCM_G726, CODEC_ID_ADPCM_G726LE,
    CODEC_ID_ADPCM_IMA_QT, CODEC_ID_ADPCM_IMA_WAV, CODEC_ID_ADPCM_MS, CODEC_ID_ALAC, CODEC_ID_DCA,
    CODEC_ID_EAC3, CODEC_ID_FLAC, CODEC_ID_MP1, CODEC_ID_MP2, CODEC_ID_MP3, CODEC_ID_OPUS,
    CODEC_ID_PCM_ALAW, CODEC_ID_PCM_MULAW, CODEC_ID_VORBIS, CODEC_ID_WMA,
};
use symphonia::core::codecs::audio::{
    AudioCodecId, AudioCodecParameters, AudioDecoder, AudioDecoderOptions,
};
use symphonia::core::errors::Error as DecodeError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia_common::apple::audio::alac::MagicCookie;

use crate::caller;
use crate::measure::loudness::{Absence, Reading};
use crate::notice::{Notice, Refusal, RefusalCode, Warning, WarningCode};
use crate::output::hex;
use crate::policy::{DecodeBudget, Policy};

const MIN_SAMPLE_RATE: u32 = 44_100;
const MAX_SAMPLE_RATE: u32 = 192_000;
const MIN_BITS: u32 = 16;
const MAX_CHANNELS: usize = 2;
const MAX_SECONDS: u64 = 8 * 3600;
const MAX_BYTES: u64 = 4 << 30;

const LOSSY_CODECS: &[AudioCodecId] = &[
    CODEC_ID_AAC,
    CODEC_ID_AC3,
    CODEC_ID_ADPCM_G722,
    CODEC_ID_ADPCM_G726,
    CODEC_ID_ADPCM_G726LE,
    CODEC_ID_ADPCM_IMA_QT,
    CODEC_ID_ADPCM_IMA_WAV,
    CODEC_ID_ADPCM_MS,
    CODEC_ID_DCA,
    CODEC_ID_EAC3,
    CODEC_ID_MP1,
    CODEC_ID_MP2,
    CODEC_ID_MP3,
    CODEC_ID_OPUS,
    CODEC_ID_PCM_ALAW,
    CODEC_ID_PCM_MULAW,
    CODEC_ID_VORBIS,
    CODEC_ID_WMA,
];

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
    // Bytes past the last whole FLAC frame; a cut frame leaves some, a clean short tail none
    pub trailing_bytes: Option<u64>,
    pub peak_dbfs: Option<Reading>,
    pub decode_seconds: f64,
    pub decode_cpu_seconds: f64,
}

#[derive(Serialize, JsonSchema, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Unopened {
    UnknownFormat { detail: String },
    NoAudioTrack,
    NoCodecParameters,
    // A-law in a WAV or AAC in an MP4 demuxes and fails only at the decoder lookup, so the codec id decides
    LossyCodec,
    NoDecoder { detail: String },
    Panicked { detail: String },
}

#[derive(Serialize, JsonSchema, Clone, Copy, Debug, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SampleFormat {
    Int,
    F32,
    F64,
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

#[derive(Serialize, JsonSchema, Clone, Debug, PartialEq, Eq)]
#[serde(tag = "reason", rename_all = "snake_case")]
pub enum Stop {
    FrameLimit,
    DecodeBudget,
    // An infinite peak turns the base's gain into `-inf dB`, and a NaN passes every peak check into the base
    NonFiniteSample,
    EndOfFile { detail: String },
    DecodeError { detail: String },
    Panicked { detail: String },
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
/// `InvalidInput` when the upload cannot be opened; a file the rules refuse is a verdict, not an error
pub fn probe(path: &Path, policy: &Policy) -> io::Result<Probed> {
    let mut file = caller::open(path)?;
    let mut report = Report {
        bytes: file.metadata()?.len(),
        marker: read_marker(&mut file)?,
        ..Report::default()
    };
    if report.bytes > MAX_BYTES {
        let verdict = classify(&report);
        return Ok(Probed { report, verdict });
    }
    let started = Instant::now();
    decode(path, &mut report, &policy.decode_budget)?;
    report.decode_seconds = started.elapsed().as_secs_f64();
    let verdict = classify(&report);
    Ok(Probed { report, verdict })
}

fn read_marker(file: &mut File) -> io::Result<String> {
    let mut head = [0_u8; 4];
    let read = file.read(&mut head)?;
    Ok(head
        .iter()
        .take(read)
        .flat_map(|byte| std::ascii::escape_default(*byte))
        .map(char::from)
        .collect())
}

pub(crate) struct Source {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    pub(crate) params: AudioCodecParameters,
    packet_bytes: u64,
}

impl Source {
    pub(crate) fn next_buffer(&mut self) -> Result<Option<GenericAudioBufferRef<'_>>, DecodeError> {
        loop {
            let Some(packet) = self.format.next_packet()? else {
                return Ok(None);
            };
            if packet.track_id != self.track_id {
                continue;
            }
            self.packet_bytes += u64::try_from(packet.data.len()).unwrap_or(u64::MAX);
            return self.decoder.decode(&packet).map(Some);
        }
    }
}

// Symphonia's own arithmetic overflows on some malformed headers; only its calls are guarded, so a panic in ours stays a bug
// Relies on the default `panic = "unwind"`
fn guarded<T>(call: impl FnOnce() -> T) -> Result<T, String> {
    panic::catch_unwind(AssertUnwindSafe(call)).map_err(|payload| panic_message(&*payload))
}

fn panic_message(payload: &(dyn Any + Send)) -> String {
    if let Some(message) = payload.downcast_ref::<&str>() {
        return (*message).to_owned();
    }
    if let Some(message) = payload.downcast_ref::<String>() {
        return message.clone();
    }
    "panic without a message".to_owned()
}

// `None` with `unopened` recorded when the file never reaches a decoder
pub(crate) fn open(path: &Path, report: &mut Report) -> io::Result<Option<Source>> {
    let stream = MediaSourceStream::new(
        Box::new(File::open(path)?),
        MediaSourceStreamOptions::default(),
    );
    let probed = guarded(|| {
        symphonia::default::get_probe().probe(
            &Hint::new(),
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
    });
    let format = match probed {
        Ok(Ok(format)) => format,
        Ok(Err(error)) => {
            report.unopened = Some(Unopened::UnknownFormat {
                detail: error.to_string(),
            });
            return Ok(None);
        }
        Err(detail) => {
            report.unopened = Some(Unopened::Panicked { detail });
            return Ok(None);
        }
    };
    report.container = Some(format.format_info().short_name);

    let Some(track) = format.default_track(TrackType::Audio) else {
        report.unopened = Some(Unopened::NoAudioTrack);
        return Ok(None);
    };
    let track_id = track.id;
    report.claimed_frames = track.num_frames;
    let Some(CodecParameters::Audio(params)) = track.codec_params.clone() else {
        report.unopened = Some(Unopened::NoCodecParameters);
        return Ok(None);
    };
    report.codec = Some(codec_name(params.codec));
    report.sample_rate = params.sample_rate;
    report.channels = params.channels.as_ref().map(Channels::count);
    report.bits_per_sample = params.bits_per_sample.filter(|bits| *bits > 0);
    // CAF writes 0 and MP4 nothing for ALAC, whose depth lives in the magic cookie
    if params.codec == CODEC_ID_ALAC && report.bits_per_sample.is_none() {
        report.bits_per_sample = params
            .extra_data
            .as_deref()
            .and_then(|cookie| guarded(|| MagicCookie::read(cookie)).ok()?.ok())
            .map(|cookie| u32::from(cookie.bit_depth));
    }

    if LOSSY_CODECS.contains(&params.codec) {
        report.unopened = Some(Unopened::LossyCodec);
        return Ok(None);
    }
    let made = guarded(|| {
        symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default().verify(true))
    });
    let decoder = match made {
        Ok(Ok(decoder)) => decoder,
        Ok(Err(error)) => {
            report.unopened = Some(Unopened::NoDecoder {
                detail: error.to_string(),
            });
            return Ok(None);
        }
        Err(detail) => {
            report.unopened = Some(Unopened::Panicked { detail });
            return Ok(None);
        }
    };
    Ok(Some(Source {
        format,
        decoder,
        track_id,
        params,
        packet_bytes: 0,
    }))
}

fn thread_cpu_seconds() -> f64 {
    let now = clock_gettime(ClockId::ThreadCPUTime);
    #[expect(
        clippy::cast_precision_loss,
        reason = "Seconds of CPU time stay far below 2^52"
    )]
    let seconds = now.tv_sec as f64 + now.tv_nsec as f64 / 1e9;
    seconds
}

#[derive(Default)]
struct Scratch {
    ints: Vec<i32>,
    floats: Vec<f64>,
    singles: Vec<f32>,
    bytes: Vec<u8>,
    peak: f64,
    non_finite: bool,
}

impl Scratch {
    fn read(&mut self, buffer: &GenericAudioBufferRef<'_>) -> SampleFormat {
        self.bytes.clear();
        match buffer {
            GenericAudioBufferRef::F32(_) => {
                buffer.copy_to_vec_interleaved(&mut self.singles);
                for sample in &self.singles {
                    self.bytes.extend_from_slice(&sample.to_le_bytes());
                    self.peak = self.peak.max(f64::from(sample.abs()));
                    self.non_finite |= !sample.is_finite();
                }
                SampleFormat::F32
            }
            GenericAudioBufferRef::F64(_) => {
                buffer.copy_to_vec_interleaved(&mut self.floats);
                for sample in &self.floats {
                    self.bytes.extend_from_slice(&sample.to_le_bytes());
                    self.peak = self.peak.max(sample.abs());
                    self.non_finite |= !sample.is_finite();
                }
                SampleFormat::F64
            }
            GenericAudioBufferRef::U8(_)
            | GenericAudioBufferRef::U16(_)
            | GenericAudioBufferRef::U24(_)
            | GenericAudioBufferRef::U32(_)
            | GenericAudioBufferRef::S8(_)
            | GenericAudioBufferRef::S16(_)
            | GenericAudioBufferRef::S24(_)
            | GenericAudioBufferRef::S32(_) => {
                buffer.copy_to_vec_interleaved(&mut self.ints);
                for sample in &self.ints {
                    self.bytes.extend_from_slice(&sample.to_le_bytes());
                    self.peak = self.peak.max(f64::from(*sample).abs() / 2_147_483_648.0);
                }
                SampleFormat::Int
            }
        }
    }
}

fn decode(path: &Path, report: &mut Report, budget: &DecodeBudget) -> io::Result<()> {
    let Some(mut source) = open(path, report)? else {
        return Ok(());
    };
    // Rate, channels and depth are fixed when the decoder opens, so a file they refuse is never decoded
    if format_refusal(report).is_some() {
        return Ok(());
    }
    let codec = source.params.codec;
    let rate = source.params.sample_rate.unwrap_or(MAX_SAMPLE_RATE);
    let frame_limit = u64::from(rate) * MAX_SECONDS;
    let started_cpu = thread_cpu_seconds();
    let mut hasher = Sha256::new();
    let mut scratch = Scratch::default();

    loop {
        crate::cancel::check()?;
        let buffer = match guarded(|| source.next_buffer()) {
            Ok(Ok(Some(buffer))) => buffer,
            Ok(Ok(None)) => break,
            Ok(Err(error)) => {
                report.stopped_by = Some(stop(&error));
                break;
            }
            Err(detail) => {
                report.stopped_by = Some(Stop::Panicked { detail });
                break;
            }
        };
        let channels = buffer.spec().channels().count().max(1);
        report.sample_rate = Some(buffer.spec().rate());
        report.channels = Some(channels);
        report.decoded_frames += u64::try_from(buffer.frames()).unwrap_or(u64::MAX);
        match guarded(|| scratch.read(&buffer)) {
            Ok(format) => report.sample_format = Some(format),
            Err(detail) => {
                report.stopped_by = Some(Stop::Panicked { detail });
                break;
            }
        }
        hasher.update(&scratch.bytes);
        if scratch.non_finite {
            report.stopped_by = Some(Stop::NonFiniteSample);
            break;
        }
        if report.decoded_frames > frame_limit {
            report.stopped_by = Some(Stop::FrameLimit);
            break;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "Frame counts stay far below 2^52"
        )]
        let audio_seconds = report.decoded_frames as f64 / f64::from(rate);
        report.decode_cpu_seconds = thread_cpu_seconds() - started_cpu;
        if !budget.allows(report.decode_cpu_seconds, audio_seconds) {
            report.stopped_by = Some(Stop::DecodeBudget);
            break;
        }
    }

    // A decoder that panicked is in no state to verify anything
    if matches!(report.stopped_by, Some(Stop::Panicked { .. })) {
        return Ok(());
    }
    report.md5 = match guarded(|| source.decoder.finalize().verify_ok) {
        Ok(Some(true)) => Md5::Match,
        Ok(Some(false)) => Md5::Mismatch,
        Ok(None) if codec == CODEC_ID_FLAC => Md5::Absent,
        Ok(None) => Md5::NotApplicable,
        Err(detail) => {
            report.stopped_by = Some(Stop::Panicked { detail });
            return Ok(());
        }
    };
    report.pcm_sha256 = Some(hex(&hasher.finalize()));
    // A non-finite sample leaves no peak to report, and an infinite one would not serialize
    if !scratch.non_finite {
        report.peak_dbfs = Some(if scratch.peak > 0.0 {
            Reading::Value {
                value: 20.0 * scratch.peak.log10(),
            }
        } else {
            Reading::Absent {
                reason: Absence::DigitalSilence,
            }
        });
    }
    if report.container == Some("flac") {
        report.trailing_bytes = flac_frames_offset(path)?
            .map(|offset| report.bytes.saturating_sub(offset + source.packet_bytes));
    }
    Ok(())
}

// Symphonia keeps the first frame's offset private, so the metadata blocks are walked here
fn flac_frames_offset(path: &Path) -> io::Result<Option<u64>> {
    let mut file = BufReader::new(File::open(path)?);
    let mut offset = 0_u64;
    let mut head = [0_u8; 10];
    loop {
        file.seek(SeekFrom::Start(offset))?;
        if file.read_exact(&mut head).is_err() {
            return Ok(None);
        }
        if head.starts_with(b"fLaC") {
            break;
        }
        if !head.starts_with(b"ID3") {
            return Ok(None);
        }
        let [.., flags, size_0, size_1, size_2, size_3] = head;
        let size = [size_0, size_1, size_2, size_3]
            .iter()
            .fold(0_u64, |size, byte| (size << 7) | u64::from(byte & 0x7f));
        let footer = if flags & 0x10 == 0 { 0 } else { 10 };
        offset += 10 + size + footer;
    }
    offset += 4;
    let mut block = [0_u8; 4];
    loop {
        file.seek(SeekFrom::Start(offset))?;
        if file.read_exact(&mut block).is_err() {
            return Ok(None);
        }
        let [flags, length @ ..] = block;
        offset += 4 + u64::from(u32::from_be_bytes([0, length[0], length[1], length[2]]));
        if flags & 0x80 != 0 {
            return Ok(Some(offset));
        }
    }
}

fn stop(error: &DecodeError) -> Stop {
    if let DecodeError::IoError(io) = error {
        let detail = format!("io: {:?}: {io}", io.kind());
        if io.kind() == io::ErrorKind::UnexpectedEof {
            return Stop::EndOfFile { detail };
        }
        return Stop::DecodeError { detail };
    }
    Stop::DecodeError {
        detail: error.to_string(),
    }
}

fn codec_name(codec: AudioCodecId) -> String {
    symphonia::default::get_codecs()
        .get_audio_decoder(codec)
        .map_or_else(
            || format!("{codec:?}"),
            |info| info.codec.info.short_name.to_owned(),
        )
}

fn classify(report: &Report) -> Verdict {
    if let Some(refusal) = refusal(report) {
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
        Stop::DecodeError { detail } => Notice::new(RefusalCode::Corrupt, detail.clone()),
        Stop::Panicked { detail } => {
            Notice::new(RefusalCode::Corrupt, format!("decoder panicked: {detail}"))
        }
    }
}

fn refusal(report: &Report) -> Option<Refusal> {
    if report.bytes > MAX_BYTES {
        return Some(Notice::new(
            RefusalCode::TooLarge,
            format!("{} bytes", report.bytes),
        ));
    }
    if let Some(unopened) = &report.unopened {
        return Some(unopened_refusal(unopened, report));
    }
    if let Some(refused) = format_refusal(report) {
        return Some(refused);
    }
    let tolerated_tail = tolerated_tail(report).is_some();
    if let Some(stop) = &report.stopped_by
        && !tolerated_tail
    {
        return Some(stop_refusal(stop, report));
    }
    // After the stops, since an MD5 over a decode cut short always mismatches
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
    None
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn classify_gives_each_report_its_code_in_rule_order() {
        for (name, report, expected) in cases() {
            let outcome = match classify(&report) {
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
