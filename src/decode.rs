use std::any::Any;
use std::fs::File;
use std::io::{self, Write};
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
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::{MediaSource, MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia_common::apple::audio::alac::MagicCookie;

use crate::fault;
use crate::policy::DecodeBudget;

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

pub(crate) enum Halt {
    // Cancellation and other faults of the tool, never the file's
    Failed(io::Error),
    // The file stopped decoding; a verdict for the upload, a fault for anything already accepted
    Stopped(Stop),
}

impl From<Halt> for io::Error {
    fn from(halt: Halt) -> Self {
        match halt {
            Halt::Failed(error) => error,
            Halt::Stopped(stop) => Self::other(format!("decode stopped: {stop:?}")),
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
    track_id: u32,
    codec_id: AudioCodecId,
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
    open_source(Box::new(File::open(path)?), budget)
}

fn open_source(source: Box<dyn MediaSource>, budget: Option<DecodeBudget>) -> io::Result<Opened> {
    // Before the open, since a header of many chunks costs CPU in the reader's walk before any packet
    let started_cpu = thread_cpu_seconds();
    let mut header = Header::default();
    let opened = open_decoder(source, &mut header)?;
    let decoder = opened.map(|(reader, audio, track_id, params)| Decoder {
        reader,
        audio,
        track_id,
        codec_id: params.codec,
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
    let Opened { header, decoder } = open(path, None)?;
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

type Parts = (
    Box<dyn FormatReader>,
    Box<dyn AudioDecoder>,
    u32,
    AudioCodecParameters,
);

fn open_decoder(
    source: Box<dyn MediaSource>,
    header: &mut Header,
) -> io::Result<Result<Parts, Unopened>> {
    let stream = MediaSourceStream::new(source, MediaSourceStreamOptions::default());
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
        Ok(Err(DecodeError::IoError(error))) if error.raw_os_error().is_some() => {
            return Err(read_failed(&error));
        }
        Ok(Err(error)) => {
            return Ok(Err(Unopened::UnknownFormat {
                detail: error.to_string(),
            }));
        }
        Err(detail) => return Ok(Err(Unopened::Panicked { detail })),
    };
    header.container = Some(format.format_info().short_name);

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
        let (spec, frames, format) = match decoded {
            Ok(Ok(Some(chunk))) => chunk,
            Ok(Ok(None)) => return Ok(None),
            Ok(Err(DecodeError::IoError(error))) if error.raw_os_error().is_some() => {
                return Err(Halt::Failed(read_failed(&error)));
            }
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

    // The tool's 16-bit base as ffmpeg's `s16le`, to the end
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
        Ok(())
    }

    // A decoder that panicked is in no state to verify anything, so call this only after a clean end or a stop
    pub(crate) fn finish(mut self) -> Result<Finished, Stop> {
        let md5 = guarded(|| self.audio.finalize().verify_ok)
            .map_err(|detail| Stop::Panicked { detail })?;
        Ok(Finished {
            md5,
            packet_bytes: self.packet_bytes,
        })
    }
}

fn next_buffer<'decoder>(
    format: &mut dyn FormatReader,
    decoder: &'decoder mut dyn AudioDecoder,
    track_id: u32,
    packet_bytes: &mut u64,
) -> Result<Option<GenericAudioBufferRef<'decoder>>, DecodeError> {
    loop {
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

// The OS refused a read, which the file cannot cause; Symphonia's own end-of-stream and size errors carry no OS code
fn read_failed(error: &io::Error) -> io::Error {
    fault::host(error.kind(), format!("read failed: {error}"))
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
    use std::io::{Cursor, Read, Seek, SeekFrom};

    use super::*;

    // A device that fails reads past `fails_at`, as a dying disk or a dropped network mount does
    struct Failing {
        bytes: Cursor<Vec<u8>>,
        fails_at: u64,
    }

    impl Read for Failing {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            if self.bytes.position() >= self.fails_at {
                return Err(io::Error::from_raw_os_error(
                    rustix::io::Errno::IO.raw_os_error(),
                ));
            }
            let room =
                usize::try_from(self.fails_at - self.bytes.position()).map_err(io::Error::other)?;
            let end = buffer.len().min(room);
            self.bytes.read(&mut buffer[..end])
        }
    }

    impl Seek for Failing {
        fn seek(&mut self, position: SeekFrom) -> io::Result<u64> {
            self.bytes.seek(position)
        }
    }

    impl MediaSource for Failing {
        fn is_seekable(&self) -> bool {
            true
        }

        fn byte_len(&self) -> Option<u64> {
            Some(self.bytes.get_ref().len() as u64)
        }
    }

    // A read the device failed says nothing about the upload, so it is a retry, never a `corrupt` refusal
    #[test]
    fn a_failed_read_mid_decode_is_a_host_fault() {
        let bytes = fixture_gen::build("wav-s16.wav").unwrap().bytes;
        let fails_at = bytes.len() as u64 / 2;
        let source = Failing {
            bytes: Cursor::new(bytes),
            fails_at,
        };
        let mut decoder = open_source(Box::new(source), None)
            .unwrap()
            .decoder
            .unwrap();
        let halt = loop {
            match decoder.next() {
                Ok(Some(_)) => {}
                Ok(None) => panic!("decoded past the failed read"),
                Err(halt) => break halt,
            }
        };
        let Halt::Failed(error) = halt else {
            panic!("a read error became a verdict");
        };
        assert!(fault::is_host(&error), "{error}");
    }
}
