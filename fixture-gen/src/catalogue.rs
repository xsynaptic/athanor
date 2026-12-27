use crate::Error;
use crate::aiff::{self, Container as AiffContainer};
use crate::alac::{self, Encoding};
use crate::caf;
use crate::flac::{self, Md5, TotalFrames};
use crate::id3;
use crate::mp4;
use crate::pcm::Pcm;
use crate::signal::{Signal, seconds_to_frames};
use crate::wav::{self, Header};

const SECONDS: f64 = 10.5;
const CLAIMED_SECONDS: f64 = 10.0 * 60.0 * 60.0;
// Under a second, the shortfall real unfinalized encodes show
const SHORT_TAIL_FRAMES: usize = 2_000;
const STEREO_FREQUENCIES: [f64; 2] = [997.0, 1499.0];
const PEAK_DBFS: f64 = -3.0;
const OVER_PEAK_DBFS: f64 = 3.0;

pub struct Fixture {
    pub name: &'static str,
    pub kind: Kind,
    // What a lossless decode yields; for `Truncated`, what the header promises
    pub pcm: Pcm,
    pub bytes: Vec<u8>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Valid,
    LyingHeader {
        claimed_frames: usize,
    },
    Truncated,
    // STREAMINFO claims more than the stream holds; `accepted` when probe lets it pass with a warning
    ShortTail {
        claimed_frames: usize,
        accepted: bool,
    },
    // Refused by design while Symphonia reads only RIFF
    Rf64,
    // A state only a real decode reaches; `code` is the refusal or warning probe gives it
    Flagged {
        code: &'static str,
    },
}

#[derive(Clone, Copy)]
enum Container {
    Wav(Header),
    Rf64,
    WavMp3,
    WavAlaw,
    Aiff(AiffContainer),
    Flac,
    OggFlac,
    M4a(Encoding),
    CafLpcm,
    CafAlac(Encoding),
}

#[derive(Clone, Copy)]
enum Format {
    Int(u16),
    F32,
    F64,
}

#[derive(Clone, Copy)]
enum Content {
    Sine,
    OverSine,
    Silence,
    ClippedSquare,
    DcOffset,
    Empty,
}

#[derive(Clone, Copy)]
enum Alteration {
    None,
    Id3v2Prefix,
    ClaimedLength,
    Truncate,
    ShortTail(Tail),
    // A byte inside a mid-stream frame inverted, so its CRC fails
    DamagedFrame,
    Md5(Md5Alteration),
}

#[derive(Clone, Copy)]
enum Md5Alteration {
    Unset,
    Wrong,
}

#[derive(Clone, Copy)]
enum Tail {
    WholeFrame,
    // One byte off the end breaks the last frame's CRC, so the demuxer drops it
    CutFrame,
    Md5Set,
}

#[derive(Clone, Copy)]
struct Spec {
    name: &'static str,
    container: Container,
    format: Format,
    sample_rate: u32,
    channels: u16,
    content: Content,
    alteration: Alteration,
    flagged: Option<&'static str>,
}

const fn spec(name: &'static str, container: Container, format: Format) -> Spec {
    Spec {
        name,
        container,
        format,
        sample_rate: 44_100,
        channels: 2,
        content: Content::Sine,
        alteration: Alteration::None,
        flagged: None,
    }
}

const fn at_rate(spec: Spec, sample_rate: u32) -> Spec {
    Spec {
        sample_rate,
        ..spec
    }
}

const fn mono(spec: Spec) -> Spec {
    with_channels(spec, 1)
}

const fn with_channels(spec: Spec, channels: u16) -> Spec {
    Spec { channels, ..spec }
}

const fn flagged(spec: Spec, code: &'static str) -> Spec {
    Spec {
        flagged: Some(code),
        ..spec
    }
}

const fn with_content(spec: Spec, content: Content) -> Spec {
    Spec { content, ..spec }
}

const fn altered(spec: Spec, alteration: Alteration) -> Spec {
    Spec { alteration, ..spec }
}

const U8: Format = Format::Int(8);
const S16: Format = Format::Int(16);
const S24: Format = Format::Int(24);
const S32: Format = Format::Int(32);
const WAV: Container = Container::Wav(Header::Plain);
const WAV_EXTENSIBLE: Container = Container::Wav(Header::Extensible);

const SPECS: &[Spec] = &[
    spec("wav-s16.wav", WAV, S16),
    spec("wav-s24.wav", WAV, S24),
    spec("wav-s32.wav", WAV, S32),
    spec("wav-f32.wav", WAV, Format::F32),
    spec("wav-f64.wav", WAV, Format::F64),
    // flacenc 0.5.1 refuses rates above 96 kHz, so the 192 kHz upper bound is a WAV
    at_rate(spec("wav-s24-192k.wav", WAV, S24), 192_000),
    spec("wav-extensible-s24.wav", WAV_EXTENSIBLE, S24),
    spec("wav-extensible-f32.wav", WAV_EXTENSIBLE, Format::F32),
    mono(spec("wav-mono-s16.wav", WAV, S16)),
    altered(spec("wav-id3v2.wav", WAV, S16), Alteration::Id3v2Prefix),
    altered(spec("wav-truncated.wav", WAV, S16), Alteration::Truncate),
    spec("rf64-s16.wav", Container::Rf64, S16),
    spec("aiff-s16.aiff", Container::Aiff(AiffContainer::Aiff), S16),
    spec("aiff-s24.aiff", Container::Aiff(AiffContainer::Aiff), S24),
    spec("aiff-s32.aiff", Container::Aiff(AiffContainer::Aiff), S32),
    spec(
        "aifc-sowt-s16.aifc",
        Container::Aiff(AiffContainer::AifcSowt),
        S16,
    ),
    spec(
        "aifc-f32.aifc",
        Container::Aiff(AiffContainer::Aifc),
        Format::F32,
    ),
    spec("flac-s16.flac", Container::Flac, S16),
    spec("flac-s24.flac", Container::Flac, S24),
    mono(spec("flac-mono-s16.flac", Container::Flac, S16)),
    at_rate(spec("flac-s24-48k.flac", Container::Flac, S24), 48_000),
    at_rate(spec("flac-s24-96k.flac", Container::Flac, S24), 96_000),
    altered(
        spec("flac-id3v2.flac", Container::Flac, S16),
        Alteration::Id3v2Prefix,
    ),
    altered(
        spec("flac-lying-header.flac", Container::Flac, S16),
        Alteration::ClaimedLength,
    ),
    altered(
        spec("flac-truncated.flac", Container::Flac, S16),
        Alteration::Truncate,
    ),
    altered(
        spec("flac-short-tail.flac", Container::Flac, S16),
        Alteration::ShortTail(Tail::WholeFrame),
    ),
    altered(
        spec("flac-short-tail-cut-frame.flac", Container::Flac, S16),
        Alteration::ShortTail(Tail::CutFrame),
    ),
    altered(
        spec("flac-short-tail-md5.flac", Container::Flac, S16),
        Alteration::ShortTail(Tail::Md5Set),
    ),
    spec("alac-s16.m4a", Container::M4a(Encoding::Compressed), S16),
    spec("alac-s24.m4a", Container::M4a(Encoding::Verbatim), S24),
    spec("caf-s16.caf", Container::CafLpcm, S16),
    spec("caf-s24.caf", Container::CafLpcm, S24),
    spec("caf-f32.caf", Container::CafLpcm, Format::F32),
    spec(
        "caf-alac-s16.caf",
        Container::CafAlac(Encoding::Compressed),
        S16,
    ),
    with_content(spec("silence.flac", Container::Flac, S16), Content::Silence),
    with_content(
        spec("clipped-square.flac", Container::Flac, S16),
        Content::ClippedSquare,
    ),
    with_content(
        spec("dc-offset.flac", Container::Flac, S16),
        Content::DcOffset,
    ),
    // The 48 kHz square wave never passes full scale itself, but resampling it to 44.1 kHz does
    with_content(
        spec("wav-f32-over.wav", WAV, Format::F32),
        Content::OverSine,
    ),
    with_content(
        at_rate(spec("wav-f32-over-48k.wav", WAV, Format::F32), 48_000),
        Content::OverSine,
    ),
    with_content(
        at_rate(spec("wav-s16-hot-48k.wav", WAV, S16), 48_000),
        Content::ClippedSquare,
    ),
    spec("ogg-flac-s16.oga", Container::OggFlac, S16),
    spec("ogg-flac-s24.oga", Container::OggFlac, S24),
    mono(spec("ogg-flac-mono-s16.oga", Container::OggFlac, S16)),
    altered(
        spec("ogg-flac-truncated.oga", Container::OggFlac, S16),
        Alteration::Truncate,
    ),
    flagged(spec("wav-u8.wav", WAV, U8), "bit_depth_too_low"),
    flagged(
        with_content(
            with_channels(spec("wav-3ch-s16.wav", WAV, S16), 3),
            Content::Silence,
        ),
        "too_many_channels",
    ),
    flagged(
        with_content(spec("wav-empty.wav", WAV, S16), Content::Empty),
        "empty",
    ),
    // Symphonia's WAV reader knows no MP3 format tag, so this never reaches the lossy check
    flagged(
        spec("wav-mp3.wav", Container::WavMp3, S16),
        "unsupported_format",
    ),
    flagged(spec("wav-alaw.wav", Container::WavAlaw, S16), "lossy_codec"),
    flagged(
        altered(
            spec("flac-damaged-frame.flac", Container::Flac, S16),
            Alteration::DamagedFrame,
        ),
        "corrupt",
    ),
    flagged(
        altered(
            spec("flac-md5-mismatch.flac", Container::Flac, S16),
            Alteration::Md5(Md5Alteration::Wrong),
        ),
        "corrupt",
    ),
    flagged(
        altered(
            spec("flac-md5-unset.flac", Container::Flac, S16),
            Alteration::Md5(Md5Alteration::Unset),
        ),
        "checksum_absent",
    ),
];

// Kinds come without building, so a test builds only the fixtures it checks
pub fn entries() -> impl Iterator<Item = (&'static str, Kind)> {
    SPECS.iter().map(|spec| (spec.name, spec.kind()))
}

pub fn build(name: &str) -> Result<Fixture, Error> {
    let spec = SPECS
        .iter()
        .find(|spec| spec.name == name)
        .ok_or_else(|| format!("no fixture named {name}"))?;
    spec.build()
}

impl Spec {
    fn build(&self) -> Result<Fixture, Error> {
        if matches!(
            self.alteration,
            Alteration::ClaimedLength
                | Alteration::ShortTail(_)
                | Alteration::DamagedFrame
                | Alteration::Md5(_)
        ) && !matches!(self.container, Container::Flac)
        {
            return Err("only FLAC fixtures carry a length claim, frame CRCs and an MD5".into());
        }
        let pcm = self.pcm()?;

        let mut bytes = match self.container {
            Container::Wav(header) => wav::riff(&pcm, header)?,
            Container::Rf64 => wav::rf64(&pcm)?,
            Container::WavMp3 => wav::mp3(&pcm)?,
            Container::WavAlaw => wav::alaw(&pcm)?,
            Container::Aiff(container) => aiff::aiff(&pcm, container)?,
            Container::Flac => {
                let total_frames = match self.alteration {
                    Alteration::ClaimedLength => TotalFrames::Claimed(self.claimed_frames()),
                    Alteration::ShortTail(_) => {
                        TotalFrames::Claimed(pcm.frames() + SHORT_TAIL_FRAMES)
                    }
                    Alteration::None
                    | Alteration::Id3v2Prefix
                    | Alteration::Truncate
                    | Alteration::DamagedFrame
                    | Alteration::Md5(_) => TotalFrames::Actual,
                };
                let md5 = match self.alteration {
                    Alteration::ShortTail(Tail::WholeFrame | Tail::CutFrame)
                    | Alteration::Md5(Md5Alteration::Unset) => Md5::Unset,
                    Alteration::Md5(Md5Alteration::Wrong) => Md5::Wrong,
                    Alteration::ShortTail(Tail::Md5Set)
                    | Alteration::None
                    | Alteration::Id3v2Prefix
                    | Alteration::ClaimedLength
                    | Alteration::Truncate
                    | Alteration::DamagedFrame => Md5::Set,
                };
                flac::flac(&pcm, total_frames, md5)?
            }
            Container::OggFlac => flac::ogg_flac(&pcm)?,
            Container::M4a(encoding) => mp4::m4a(&pcm, &alac::alac(&pcm, encoding)?)?,
            Container::CafLpcm => caf::caf_lpcm(&pcm)?,
            Container::CafAlac(encoding) => caf::caf_alac(&pcm, &alac::alac(&pcm, encoding)?)?,
        };

        match self.alteration {
            Alteration::Truncate => bytes.truncate(bytes.len() / 2),
            Alteration::ShortTail(Tail::CutFrame) => bytes.truncate(bytes.len() - 1),
            Alteration::DamagedFrame => {
                let middle = bytes.len() / 2;
                let byte = bytes.get_mut(middle).ok_or("fixture has no middle byte")?;
                *byte = !*byte;
            }
            Alteration::Id3v2Prefix => {
                let mut prefixed = id3::id3v2_tag("athanor fixture")?;
                prefixed.append(&mut bytes);
                bytes = prefixed;
            }
            Alteration::None
            | Alteration::ClaimedLength
            | Alteration::ShortTail(Tail::WholeFrame | Tail::Md5Set)
            | Alteration::Md5(_) => {}
        }

        Ok(Fixture {
            name: self.name,
            kind: self.kind(),
            pcm,
            bytes,
        })
    }

    fn kind(&self) -> Kind {
        if let Some(code) = self.flagged {
            return Kind::Flagged { code };
        }
        match (self.container, self.alteration) {
            (_, Alteration::ShortTail(tail)) => Kind::ShortTail {
                claimed_frames: seconds_to_frames(self.sample_rate, SECONDS) + SHORT_TAIL_FRAMES,
                accepted: matches!(tail, Tail::WholeFrame),
            },
            (Container::Rf64, _) => Kind::Rf64,
            (_, Alteration::ClaimedLength) => Kind::LyingHeader {
                claimed_frames: self.claimed_frames(),
            },
            (_, Alteration::Truncate) => Kind::Truncated,
            (
                _,
                Alteration::None
                | Alteration::Id3v2Prefix
                | Alteration::DamagedFrame
                | Alteration::Md5(_),
            ) => Kind::Valid,
        }
    }

    fn claimed_frames(&self) -> usize {
        seconds_to_frames(self.sample_rate, CLAIMED_SECONDS)
    }

    fn pcm(&self) -> Result<Pcm, Error> {
        let frames = seconds_to_frames(self.sample_rate, SECONDS);
        let signal = match self.content {
            Content::Sine | Content::OverSine => {
                let peak = if matches!(self.content, Content::OverSine) {
                    OVER_PEAK_DBFS
                } else {
                    PEAK_DBFS
                };
                let frequencies = STEREO_FREQUENCIES
                    .get(..usize::from(self.channels))
                    .ok_or("sine fixtures are mono or stereo")?;
                Signal::sine(self.sample_rate, frames, frequencies, peak)
            }
            Content::Silence => Signal::silence(self.sample_rate, self.channels, frames),
            Content::ClippedSquare => {
                Signal::clipped_square(self.sample_rate, self.channels, frames, 100.0)
            }
            Content::DcOffset => Signal::dc_offset(self.sample_rate, self.channels, frames, 0.25),
            Content::Empty => Signal::silence(self.sample_rate, self.channels, 0),
        };
        Ok(match self.format {
            Format::Int(bits) => signal.quantize(bits)?,
            Format::F32 => signal.to_f32(),
            Format::F64 => signal.to_f64(),
        })
    }
}
