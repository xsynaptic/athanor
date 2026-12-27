mod fragments;
mod source;

use std::any::Any;
use std::io::{self, Seek, Write};
use std::panic::{self, AssertUnwindSafe};
use std::path::Path;

use rustix::time::{ClockId, clock_gettime};
use schemars::JsonSchema;
use serde::Serialize;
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
use symphonia::core::formats::well_known::FORMAT_ID_ISOMP4;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia_common::apple::audio::alac::MagicCookie;

use crate::policy::DecodeBudget;

use source::{ReadAt, ReadBudget, ReadFailure};

pub(crate) use fragments::past_id3v2;
pub(crate) use source::Source;

// Callers cap a job at 1 GB, and the densest tags known turn 32 MiB of file into about 880 MiB of memory
const READ_LIMIT_MIB: u64 = 32;
const READ_LIMIT: u64 = READ_LIMIT_MIB << 20;
// Real codecs stop at 65,535 frames a packet, so this only catches made-up lengths; it allows about 64 MiB
const MAX_PACKET_SAMPLES: u64 = 1 << 24;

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

impl Stop {
    // The tool's own stops, which say nothing about the audio left undecoded
    pub(crate) fn is_the_tool_s(&self) -> bool {
        match self {
            Self::FrameLimit | Self::DecodeBudget | Self::NonFiniteSample => true,
            Self::EndOfFile { .. } | Self::DecodeError { .. } | Self::Panicked { .. } => false,
        }
    }

    fn from_decode(error: &DecodeError) -> Self {
        if let DecodeError::IoError(io) = error {
            let detail = format!("io: {:?}: {io}", io.kind());
            if io.kind() == io::ErrorKind::UnexpectedEof {
                return Self::EndOfFile { detail };
            }
            return Self::DecodeError { detail };
        }
        Self::DecodeError {
            detail: error.to_string(),
        }
    }
}

// What the container and codec claim, read before any decode; filled as far as the open got
#[derive(Default)]
pub(crate) struct Header {
    pub(crate) container: Option<&'static str>,
    pub(crate) codec: Option<String>,
    pub(crate) sample_rate: Option<u32>,
    pub(crate) channels: Option<usize>,
    pub(crate) bits_per_sample: Option<u32>,
    pub(crate) claimed_frames: Option<u64>,
}

#[derive(Clone, Copy)]
pub(crate) struct Spec {
    pub(crate) rate: u32,
    pub(crate) channels: usize,
}

pub(crate) enum Samples<'chunk> {
    Int(&'chunk [i32]),
    // F32 widens exactly, so `as f32` gives back the decoded sample
    Float(&'chunk [f64]),
}

pub(crate) struct Chunk<'chunk> {
    pub(crate) spec: Spec,
    pub(crate) frames: u64,
    pub(crate) format: SampleFormat,
    pub(crate) samples: Samples<'chunk>,
}

#[derive(Debug)]
pub(crate) enum Halt {
    // Cancellation and other faults of the tool, never the file's
    Failed(io::Error),
    // The file stopped decoding; a verdict for the upload, a fault for anything already accepted
    Stopped(Stop),
    // This is not a `Stop` because those variants are part of the manifest's schema, which callers pin
    ReadLimit,
}

impl From<Halt> for io::Error {
    fn from(halt: Halt) -> Self {
        match halt {
            Halt::Failed(error) => error,
            Halt::Stopped(stop) => Self::other(format!("decode stopped: {stop:?}")),
            Halt::ReadLimit => Self::other(over_read_limit()),
        }
    }
}

pub(crate) struct Finished {
    pub(crate) md5: Option<bool>,
    pub(crate) packet_bytes: u64,
}

pub(crate) struct Decoder {
    reader: Box<dyn FormatReader>,
    audio: Box<dyn AudioDecoder>,
    failure: ReadFailure,
    reads: ReadBudget,
    track_id: u32,
    codec_id: AudioCodecId,
    claimed_frames: Option<u64>,
    packet_bytes: u64,
    frames: u64,
    audio_seconds: f64,
    started_cpu: f64,
    cpu_seconds: f64,
    budget: Option<DecodeBudget>,
    ints: Vec<i32>,
    floats: Vec<f64>,
}

pub(crate) struct Opened {
    pub(crate) header: Header,
    pub(crate) decoder: Result<Decoder, Unopened>,
}

// The upload as probe first meets it; a file that never reaches a decoder is `Unopened`, not an error
pub(crate) fn open(path: &Path, budget: Option<DecodeBudget>) -> io::Result<Opened> {
    open_source(Source::open(path)?, budget)
}

fn open_source<Device: ReadAt + 'static>(
    mut source: Source<Device>,
    budget: Option<DecodeBudget>,
) -> io::Result<Opened> {
    // Before the open, since a header of many chunks costs CPU in the reader's walk before any packet
    let started_cpu = thread_cpu_seconds();
    let mut header = Header::default();
    let failure = source.failure();
    let length = source.length();
    let fragments = fragments::header_bytes(&mut source, length, READ_LIMIT)?;
    source.rewind()?;
    let (source, reads) = source.limited(READ_LIMIT);
    let opened = open_decoder(source, &failure, &reads, fragments, &mut header)?;
    let claimed_frames = header.claimed_frames;
    let decoder = opened.map(|(reader, audio, track_id, params)| Decoder {
        reader,
        audio,
        failure,
        reads,
        track_id,
        codec_id: params.codec,
        claimed_frames,
        packet_bytes: 0,
        frames: 0,
        audio_seconds: 0.0,
        started_cpu,
        cpu_seconds: 0.0,
        budget,
        ints: Vec::new(),
        floats: Vec::new(),
    });
    Ok(Opened { header, decoder })
}

// The tool's own base, or an upload probe accepted, so anything short of a clean open is a fault
pub(crate) fn open_known(path: &Path) -> io::Result<(Decoder, Spec)> {
    known(path, Source::open(path)?)
}

fn known<Device: ReadAt + 'static>(
    path: &Path,
    source: Source<Device>,
) -> io::Result<(Decoder, Spec)> {
    let Opened { header, decoder } = open_source(source, None)?;
    let decoder = decoder.map_err(|unopened| {
        io::Error::other(format!("{} does not open: {unopened:?}", path.display()))
    })?;
    let (Some(rate), Some(channels)) = (header.sample_rate, header.channels) else {
        return Err(io::Error::other(format!(
            "{} has no rate or channels",
            path.display()
        )));
    };
    Ok((decoder, Spec { rate, channels }))
}

#[cfg(test)]
pub(crate) fn open_fixture(name: &str) -> (Decoder, Spec) {
    let bytes = fixture_gen::build(name).unwrap().bytes;
    let length = bytes.len() as u64;
    known(Path::new(name), Source::new(bytes, length)).unwrap()
}

type Parts = (
    Box<dyn FormatReader>,
    Box<dyn AudioDecoder>,
    u32,
    AudioCodecParameters,
);

fn open_decoder<Device: ReadAt + 'static>(
    source: Source<Device>,
    failure: &ReadFailure,
    reads: &ReadBudget,
    fragments: Option<u64>,
    header: &mut Header,
) -> io::Result<Result<Parts, Unopened>> {
    let stream = MediaSourceStream::new(Box::new(source), MediaSourceStreamOptions::default());
    let probed = guarded(|| {
        symphonia::default::get_probe().probe(
            &Hint::new(),
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )
    });
    failure.check()?;
    if reads.exceeded() {
        return Ok(Err(Unopened::UnknownFormat {
            detail: over_read_limit(),
        }));
    }
    let format = match probed {
        Ok(Ok(format)) => format,
        Ok(Err(error)) => {
            return Ok(Err(Unopened::UnknownFormat {
                detail: error.to_string(),
            }));
        }
        Err(detail) => return Ok(Err(Unopened::Panicked { detail })),
    };
    header.container = Some(format.format_info().short_name);
    if format.format_info().format == FORMAT_ID_ISOMP4
        && let Some(detail) = fragments_refused(fragments, reads.spent())
    {
        return Ok(Err(Unopened::UnknownFormat { detail }));
    }

    let Some(track) = format.default_track(TrackType::Audio) else {
        return Ok(Err(Unopened::NoAudioTrack));
    };
    let track_id = track.id;
    header.claimed_frames = track.num_frames;
    let Some(CodecParameters::Audio(params)) = track.codec_params.clone() else {
        return Ok(Err(Unopened::NoCodecParameters));
    };
    header.codec = Some(codec_name(params.codec));
    header.sample_rate = params.sample_rate;
    header.channels = params.channels.as_ref().map(Channels::count);
    header.bits_per_sample = params.bits_per_sample.filter(|bits| *bits > 0);
    // ALAC decodes at its magic cookie's depth, whatever the container claims; CAF writes 0 and MP4 nothing
    if params.codec == CODEC_ID_ALAC
        && let Some(cookie) = params
            .extra_data
            .as_deref()
            .and_then(|cookie| guarded(|| MagicCookie::read(cookie)).ok()?.ok())
    {
        header.bits_per_sample = Some(u32::from(cookie.bit_depth));
    }

    if LOSSY_CODECS.contains(&params.codec) {
        return Ok(Err(Unopened::LossyCodec));
    }
    // Symphonia's PCM decoder allocates the packet length from the header as soon as it is created, so a tiny file could ask for gigabytes
    let packet_frames = params.max_frames_per_packet.unwrap_or_default();
    let channels = header.channels.unwrap_or(1) as u64;
    if packet_frames.saturating_mul(channels) > MAX_PACKET_SAMPLES {
        return Ok(Err(Unopened::NoDecoder {
            detail: format!("claims {packet_frames} frames in one packet"),
        }));
    }
    let made = guarded(|| {
        symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default().verify(true))
    });
    let decoder = match made {
        Ok(Ok(decoder)) => decoder,
        Ok(Err(error)) => {
            return Ok(Err(Unopened::NoDecoder {
                detail: error.to_string(),
            }));
        }
        Err(detail) => return Ok(Err(Unopened::Panicked { detail })),
    };
    Ok(Ok((format, decoder, track_id, params)))
}

impl Decoder {
    pub(crate) fn frames(&self) -> u64 {
        self.frames
    }

    pub(crate) fn claimed_frames(&self) -> Option<u64> {
        self.claimed_frames
    }

    pub(crate) fn cpu_seconds(&self) -> f64 {
        self.cpu_seconds
    }

    pub(crate) fn is_flac(&self) -> bool {
        self.codec_id == CODEC_ID_FLAC
    }

    // Cancellation and the budget are checked before each packet, so a stop never lands mid-chunk
    pub(crate) fn next(&mut self) -> Result<Option<Chunk<'_>>, Halt> {
        crate::cancel::check().map_err(Halt::Failed)?;
        self.cpu_seconds = thread_cpu_seconds() - self.started_cpu;
        if let Some(budget) = &self.budget
            && !budget.allows(self.cpu_seconds, self.audio_seconds)
        {
            return Err(Halt::Stopped(Stop::DecodeBudget));
        }
        let decoded = guarded(|| {
            let Some(buffer) = next_buffer(
                self.reader.as_mut(),
                self.audio.as_mut(),
                self.track_id,
                &self.reads,
                &mut self.packet_bytes,
            )?
            else {
                return Ok(None);
            };
            let spec = Spec {
                rate: buffer.spec().rate(),
                channels: buffer.spec().channels().count().max(1),
            };
            let frames = u64::try_from(buffer.frames()).unwrap_or(u64::MAX);
            let format = copy_interleaved(&buffer, &mut self.ints, &mut self.floats);
            Ok(Some((spec, frames, format)))
        });
        self.failure.check().map_err(Halt::Failed)?;
        if self.reads.exceeded() {
            return Err(Halt::ReadLimit);
        }
        let (spec, frames, format) = match decoded {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) => return Ok(None),
            Ok(Err(error)) => return Err(Halt::Stopped(Stop::from_decode(&error))),
            Err(detail) => return Err(Halt::Stopped(Stop::Panicked { detail })),
        };
        self.frames += frames;
        #[expect(
            clippy::cast_precision_loss,
            reason = "Frame counts stay far below 2^52"
        )]
        let seconds = frames as f64 / f64::from(spec.rate.max(1));
        self.audio_seconds += seconds;
        let samples = match format {
            SampleFormat::Int => Samples::Int(&self.ints),
            SampleFormat::F32 | SampleFormat::F64 => Samples::Float(&self.floats),
        };
        Ok(Some(Chunk {
            spec,
            frames,
            format,
            samples,
        }))
    }

    pub(crate) fn write_s16(&mut self, out: &mut dyn Write) -> io::Result<()> {
        let mut bytes: Vec<u8> = Vec::new();
        while let Some(chunk) = self.next()? {
            let Samples::Int(wide) = chunk.samples else {
                return Err(io::Error::other("base decodes to float samples"));
            };
            bytes.clear();
            for sample in wide {
                let narrow = i16::try_from(sample >> 16).unwrap_or_default();
                bytes.extend_from_slice(&narrow.to_le_bytes());
            }
            out.write_all(&bytes)?;
        }
        self.require_md5()
    }

    // Every base carries an MD5, so a missing one means damage too
    pub(crate) fn require_md5(&mut self) -> io::Result<()> {
        if self.verify()? == Some(true) {
            return Ok(());
        }
        Err(io::Error::other("base FLAC's MD5 does not verify"))
    }

    // A decoder that panicked is in no state to verify anything, so call this only after a clean end or a stop
    fn verify(&mut self) -> Result<Option<bool>, Halt> {
        let verified = guarded(|| self.audio.finalize().verify_ok);
        self.failure.check().map_err(Halt::Failed)?;
        verified.map_err(|detail| Halt::Stopped(Stop::Panicked { detail }))
    }

    pub(crate) fn finish(mut self) -> Result<Finished, Halt> {
        Ok(Finished {
            md5: self.verify()?,
            packet_bytes: self.packet_bytes,
        })
    }
}

fn next_buffer<'decoder>(
    format: &mut dyn FormatReader,
    decoder: &'decoder mut dyn AudioDecoder,
    track_id: u32,
    reads: &ReadBudget,
    packet_bytes: &mut u64,
) -> Result<Option<GenericAudioBufferRef<'decoder>>, DecodeError> {
    loop {
        // The budget starts over for each packet, so skipping another track's packets does not use it up
        reads.renew();
        let Some(packet) = format.next_packet()? else {
            return Ok(None);
        };
        if packet.track_id != track_id {
            continue;
        }
        *packet_bytes += u64::try_from(packet.data.len()).unwrap_or(u64::MAX);
        return decoder.decode(&packet).map(Some);
    }
}

fn copy_interleaved(
    buffer: &GenericAudioBufferRef<'_>,
    ints: &mut Vec<i32>,
    floats: &mut Vec<f64>,
) -> SampleFormat {
    match buffer {
        GenericAudioBufferRef::F32(_) => {
            buffer.copy_to_vec_interleaved(floats);
            SampleFormat::F32
        }
        GenericAudioBufferRef::F64(_) => {
            buffer.copy_to_vec_interleaved(floats);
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
            buffer.copy_to_vec_interleaved(ints);
            SampleFormat::Int
        }
    }
}

// Fragment headers stay in memory beside what the open read, so the two share one limit
fn fragments_refused(fragments: Option<u64>, opening: u64) -> Option<String> {
    let Some(fragments) = fragments else {
        return Some("the MP4 does not start with `ftyp`".to_owned());
    };
    (opening + fragments > READ_LIMIT)
        .then(|| format!("the MP4's headers take more than {READ_LIMIT_MIB} MiB"))
}

pub(crate) fn over_read_limit() -> String {
    format!("one step of reading the file took more than {READ_LIMIT_MIB} MiB")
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

fn thread_cpu_seconds() -> f64 {
    let now = clock_gettime(ClockId::ThreadCPUTime);
    #[expect(
        clippy::cast_precision_loss,
        reason = "Seconds of CPU time stay far below 2^52"
    )]
    let seconds = now.tv_sec as f64 + now.tv_nsec as f64 / 1e9;
    seconds
}

fn codec_name(codec: AudioCodecId) -> String {
    symphonia::default::get_codecs()
        .get_audio_decoder(codec)
        .map_or_else(
            || format!("{codec:?}"),
            |info| info.codec.info.short_name.to_owned(),
        )
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::Ordering;

    use super::source::tests::FailsOnce;
    use super::*;
    use crate::fault::{self, Class};

    const SWEEP: u64 = 40;

    fn read_whole<Device: ReadAt + 'static>(source: Source<Device>) -> Result<String, Halt> {
        let opened = open_source(source, None).map_err(Halt::Failed)?;
        let mut decoder = match opened.decoder {
            Ok(decoder) => decoder,
            Err(unopened) => return Ok(format!("{unopened:?}")),
        };
        while decoder.next()?.is_some() {}
        let finished = decoder.finish()?;
        Ok(format!("decoded, MD5 {:?}", finished.md5))
    }

    #[test]
    fn a_read_that_fails_once_is_never_a_verdict() {
        for name in [
            "wav-s16.wav",
            "aiff-s16.aiff",
            "caf-s16.caf",
            "flac-s16.flac",
            "flac-s24.flac",
            "alac-s16.m4a",
        ] {
            let bytes = fixture_gen::build(name).unwrap().bytes;
            let length = bytes.len() as u64;
            for step in 0..=SWEEP {
                let at = (length - 1) * step / SWEEP;
                let device = FailsOnce::new(&bytes, at, io::ErrorKind::ConnectionReset);
                let failures = Arc::clone(&device.failures);
                let outcome = read_whole(Source::new(device, length));
                assert_eq!(failures.load(Ordering::Relaxed), 1, "{name} at {at}");
                assert!(
                    matches!(&outcome, Err(Halt::Failed(error)) if fault::class(error) == Class::Host),
                    "{name} at {at}: {outcome:?}"
                );
            }
        }
    }

    #[test]
    fn a_file_lost_after_its_first_open_is_internal() {
        let lost = Path::new(env!("CARGO_MANIFEST_DIR")).join("no-such-base.flac");
        let known = open_known(&lost).err().unwrap();
        assert_eq!(fault::class(&known), Class::Internal, "{known}");
        let reopened = open(&lost, None).err().unwrap();
        assert_eq!(fault::class(&reopened), Class::Internal, "{reopened}");
    }

    #[test]
    fn a_base_whose_md5_does_not_match_is_never_rendered() {
        for (name, expected) in [
            ("flac-s16.flac", None),
            ("flac-md5-mismatch.flac", Some(Class::Internal)),
            ("flac-md5-unset.flac", Some(Class::Internal)),
        ] {
            let (mut decoder, _) = open_fixture(name);
            let written = decoder.write_s16(&mut io::sink());
            let class = written.as_ref().err().map(fault::class);
            assert_eq!(class, expected, "{name}: {written:?}");
        }
    }
}
