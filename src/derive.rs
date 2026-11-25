use std::collections::BTreeSet;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::thread;
use std::time::Instant;

use lofty::TextEncoding;
use lofty::config::WriteOptions;
use lofty::id3::v2::{
    AttachedPictureFrame, CommentFrame, ExtendedTextFrame, Frame, FrameId, Id3v2Tag,
    TextInformationFrame, TimestampFrame, UrlLinkFrame,
};
use lofty::ogg::OggPictureStorage;
use lofty::ogg::tag::VorbisComments;
use lofty::picture::{MimeType, Picture, PictureInformation, PictureType};
use lofty::tag::TagExt;
use lofty::tag::items::Timestamp;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::caller;
use crate::decode;
use crate::fault;
use crate::ffmpeg::{FFMPEG, Log, Pcm, RawInput, Simd};
use crate::measure::loudness::Reading;
use crate::output::{self, OutputFile};
use crate::policy::DerivePolicy;
use crate::progress::{self, Stage};
use crate::recipe;
use crate::stream::{self, Stream};
use crate::subprocess::run_piped;

// Fixed by ReplayGain 2.0
const REPLAYGAIN_REFERENCE_LUFS: f64 = -18.0;
const JPEG_MAGIC: &[u8] = &[0xff, 0xd8, 0xff];

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Job {
    // As the ingest manifest reports it, so a wrong or damaged object never becomes a rendition
    pub(crate) base_sha256: String,
    #[schemars(length(min = 1), extend("uniqueItems" = true))]
    pub(crate) renditions: Vec<Rendition>,
    #[serde(default)]
    pub(crate) tags: Tags,
    pub(crate) track_loudness: Option<Loudness>,
    pub(crate) album_loudness: Option<Loudness>,
    pub(crate) cover: Option<Cover>,
}

// Declared in the order the manifest lists what was made
#[derive(Deserialize, JsonSchema, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Rendition {
    Stream,
    Flac,
    Aiff,
    Mp3,
}

impl Rendition {
    fn file(self) -> &'static str {
        match self {
            Self::Stream => stream::FILE,
            Self::Flac => "download.flac",
            Self::Aiff => "download.aiff",
            Self::Mp3 => "download.mp3",
        }
    }
}

#[derive(Deserialize, JsonSchema, Default)]
#[serde(default, deny_unknown_fields)]
pub(crate) struct Tags {
    pub(crate) title: Option<String>,
    pub(crate) artist: Option<String>,
    pub(crate) album_artist: Option<String>,
    pub(crate) album: Option<String>,
    pub(crate) track_number: Option<u32>,
    pub(crate) track_total: Option<u32>,
    pub(crate) disc_number: Option<u32>,
    pub(crate) disc_total: Option<u32>,
    // ISO 8601
    pub(crate) date: Option<String>,
    pub(crate) genre: Option<String>,
    pub(crate) label: Option<String>,
    pub(crate) catalog_number: Option<String>,
    pub(crate) bpm: Option<f64>,
    pub(crate) compilation: bool,
    pub(crate) isrc: Option<String>,
    pub(crate) url: Option<String>,
    pub(crate) comment: Option<String>,
}

// The readings as an ingest or album manifest reports them
#[derive(Deserialize, JsonSchema, Clone, Copy)]
#[serde(deny_unknown_fields)]
pub(crate) struct Loudness {
    pub(crate) integrated_lufs: Reading,
    pub(crate) true_peak_dbtp: Reading,
}

// etherloom passes the pixel size the FLAC picture block records, so no image parser runs here
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cover {
    pub(crate) path: PathBuf,
    pub(crate) width: u32,
    pub(crate) height: u32,
}

#[derive(Serialize, JsonSchema, Default)]
pub(crate) struct ReplayGain {
    pub(crate) track_gain: Option<String>,
    pub(crate) track_peak: Option<String>,
    pub(crate) album_gain: Option<String>,
    pub(crate) album_peak: Option<String>,
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "rendition", rename_all = "snake_case")]
#[expect(
    clippy::large_enum_variant,
    reason = "At most four, built once per run and serialized in place"
)]
pub(crate) enum Made {
    Stream(Stream),
    Flac(Download),
    Aiff(Download),
    Mp3(Download),
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Download {
    pub(crate) file: OutputFile,
    pub(crate) recipe: String,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "DeriveTimings")]
pub(crate) struct Timings {
    pub(crate) downloads_encode: Option<f64>,
    pub(crate) total: f64,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Derived {
    pub(crate) renditions: Vec<Made>,
    pub(crate) replaygain: ReplayGain,
    pub(crate) seconds: Timings,
}

pub(crate) fn derive(
    base: &Path,
    job: &Job,
    out: &Path,
    policy: &DerivePolicy,
) -> io::Result<Derived> {
    let started = Instant::now();
    let wanted = selection(&job.renditions)?;
    let (_, base_sha256) = output::hash(&mut caller::open(base)?)?;
    if base_sha256 != job.base_sha256 {
        return Err(caller::error(format!(
            "{}: sha256 {base_sha256}, the job expects {}",
            base.display(),
            job.base_sha256
        )));
    }
    let cover = job
        .cover
        .as_ref()
        .map(|cover| read_cover(cover, policy))
        .transpose()?;
    if let Some(bpm) = job.tags.bpm
        && !(bpm.is_finite() && bpm > 0.0)
    {
        return Err(caller::error(format!("bpm {bpm}")));
    }
    let replaygain = replaygain(job);
    // Built before the encode, so a date the caller got wrong fails before any work
    let tagging = Tagging {
        id3: id3v2(&job.tags, &replaygain, cover.as_ref())?,
        vorbis: vorbis_comments(&job.tags, &replaygain, cover.as_ref())?,
    };
    fs::create_dir_all(out)?;

    let (stream, downloads) = thread::scope(|scope| {
        let stream = wanted
            .contains(&Rendition::Stream)
            .then(|| scope.spawn(|| make_stream(base, out, policy, &job.tags)));
        let downloads = downloads(base, out, &wanted, &tagging, policy);
        let stream = stream
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err(io::Error::other("stream thread panicked")))
            })
            .transpose();
        (stream, downloads)
    });
    let (downloads, downloads_encode) = downloads?;
    let mut renditions: Vec<Made> = stream?.map(Made::Stream).into_iter().collect();
    renditions.extend(downloads);
    Ok(Derived {
        renditions,
        replaygain,
        seconds: Timings {
            downloads_encode,
            total: started.elapsed().as_secs_f64(),
        },
    })
}

fn make_stream(base: &Path, out: &Path, policy: &DerivePolicy, tags: &Tags) -> io::Result<Stream> {
    progress::stage(Stage::Stream, || {
        stream::make(base, out, &policy.stream, &mp4_metadata(tags))
    })
}

fn selection(renditions: &[Rendition]) -> io::Result<BTreeSet<Rendition>> {
    let wanted: BTreeSet<Rendition> = renditions.iter().copied().collect();
    if wanted.is_empty() {
        return Err(caller::error("the job names no renditions"));
    }
    if wanted.len() != renditions.len() {
        return Err(caller::error("the job names a rendition twice"));
    }
    Ok(wanted)
}

struct Tagging {
    id3: Id3v2Tag,
    vorbis: VorbisComments,
}

fn downloads(
    base: &Path,
    out: &Path,
    wanted: &BTreeSet<Rendition>,
    tagging: &Tagging,
    policy: &DerivePolicy,
) -> io::Result<(Vec<Made>, Option<f64>)> {
    let partial = |rendition: Rendition| {
        let path = out.join(rendition.file());
        path.with_extension(format!("partial.{}", extension(&path)))
    };
    let [flac, aiff, mp3] = [Rendition::Flac, Rendition::Aiff, Rendition::Mp3]
        .map(|rendition| wanted.contains(&rendition));

    let mut downloads_encode = None;
    if aiff || mp3 {
        let started = Instant::now();
        let aiff_path = aiff.then(|| partial(Rendition::Aiff));
        let mp3_path = mp3.then(|| partial(Rendition::Mp3));
        let frames = encode(base, aiff_path.as_deref(), mp3_path.as_deref(), policy)?;
        if let Some(mp3_path) = &mp3_path {
            correct_lame_padding(mp3_path, frames)?;
        }
        downloads_encode = Some(started.elapsed().as_secs_f64());
    }

    let id3_options = WriteOptions::new().use_id3v23(true);
    if flac {
        fs::copy(base, partial(Rendition::Flac))?;
        tagging
            .vorbis
            .save_to_path(partial(Rendition::Flac), WriteOptions::new())
            .map_err(|error| fault::from_chain(&error))?;
    }
    for (selected, rendition) in [(aiff, Rendition::Aiff), (mp3, Rendition::Mp3)] {
        if selected {
            tagging
                .id3
                .save_to_path(partial(rendition), id3_options)
                .map_err(|error| fault::from_chain(&error))?;
        }
    }

    let mut made = Vec::new();
    for rendition in wanted.iter().copied() {
        let (recipe, variant): (String, fn(Download) -> Made) = match rendition {
            Rendition::Stream => continue,
            Rendition::Flac => (recipe::of(&policy.flac)?, Made::Flac),
            Rendition::Aiff => (recipe::of(&policy.aiff)?, Made::Aiff),
            Rendition::Mp3 => (recipe::of(&policy.mp3)?, Made::Mp3),
        };
        fs::rename(partial(rendition), out.join(rendition.file()))?;
        made.push(variant(Download {
            file: OutputFile::read(out, rendition.file())?,
            recipe,
        }));
    }
    Ok((made, downloads_encode))
}

fn extension(path: &Path) -> String {
    path.extension()
        .map_or_default(|extension| extension.to_string_lossy().into_owned())
}

struct CoverImage {
    picture: Picture,
    information: PictureInformation,
}

fn read_cover(cover: &Cover, policy: &DerivePolicy) -> io::Result<CoverImage> {
    let mut file = caller::open(&cover.path)?;
    let bytes = file.metadata()?.len();
    if bytes > policy.cover_max_bytes {
        return Err(caller::error(format!(
            "cover is {bytes} bytes, over {}",
            policy.cover_max_bytes
        )));
    }
    let mut data = Vec::new();
    file.read_to_end(&mut data)?;
    if !data.starts_with(JPEG_MAGIC) {
        return Err(caller::error("cover is not a JPEG"));
    }
    Ok(CoverImage {
        picture: Picture::unchecked(data)
            .pic_type(PictureType::CoverFront)
            .mime_type(MimeType::Jpeg)
            .build(),
        information: PictureInformation {
            width: cover.width,
            height: cover.height,
            color_depth: 24,
            num_colors: 0,
        },
    })
}

// Two decimals for gain and six for the linear peak, the precision players expect
fn replaygain(job: &Job) -> ReplayGain {
    let gain = |loudness: &Loudness| {
        loudness
            .integrated_lufs
            .value()
            .map(|lufs| format!("{:.2} dB", REPLAYGAIN_REFERENCE_LUFS - lufs))
    };
    let peak = |loudness: &Loudness| {
        loudness
            .true_peak_dbtp
            .value()
            .map(|dbtp| format!("{:.6}", 10_f64.powf(dbtp / 20.0)))
    };
    let track = job.track_loudness.as_ref();
    let album = job.album_loudness.as_ref();
    ReplayGain {
        track_gain: track.and_then(gain),
        track_peak: track.and_then(peak),
        album_gain: album.and_then(gain),
        album_peak: album.and_then(peak),
    }
}

fn replaygain_fields(replaygain: &ReplayGain) -> Vec<(&'static str, String)> {
    let mut fields = Vec::new();
    for (key, value) in [
        ("REPLAYGAIN_TRACK_GAIN", &replaygain.track_gain),
        ("REPLAYGAIN_TRACK_PEAK", &replaygain.track_peak),
        ("REPLAYGAIN_ALBUM_GAIN", &replaygain.album_gain),
        ("REPLAYGAIN_ALBUM_PEAK", &replaygain.album_peak),
    ] {
        if let Some(value) = value {
            fields.push((key, value.clone()));
        }
    }
    fields
}

// Vorbis has no standard URL field; `URL` follows foobar2000
fn vorbis_comments(
    tags: &Tags,
    replaygain: &ReplayGain,
    cover: Option<&CoverImage>,
) -> io::Result<VorbisComments> {
    let number = |value: Option<u32>| value.map(|value| value.to_string());
    let mut comments = VorbisComments::new();
    for (key, value) in [
        ("TITLE", tags.title.clone()),
        ("ARTIST", tags.artist.clone()),
        ("ALBUMARTIST", tags.album_artist.clone()),
        ("ALBUM", tags.album.clone()),
        ("TRACKNUMBER", number(tags.track_number)),
        ("TRACKTOTAL", number(tags.track_total)),
        ("TOTALTRACKS", number(tags.track_total)),
        ("DISCNUMBER", number(tags.disc_number)),
        ("DISCTOTAL", number(tags.disc_total)),
        ("TOTALDISCS", number(tags.disc_total)),
        ("DATE", tags.date.clone()),
        ("GENRE", tags.genre.clone()),
        ("LABEL", tags.label.clone()),
        ("ORGANIZATION", tags.label.clone()),
        ("CATALOGNUMBER", tags.catalog_number.clone()),
        ("BPM", tags.bpm.map(|bpm| bpm.to_string())),
        ("COMPILATION", tags.compilation.then(|| "1".to_owned())),
        ("ISRC", tags.isrc.clone()),
        ("URL", tags.url.clone()),
        ("COMMENT", tags.comment.clone()),
    ] {
        if let Some(value) = value {
            comments.push(key.to_owned(), value);
        }
    }
    for (key, value) in replaygain_fields(replaygain) {
        comments.push(key.to_owned(), value);
    }
    if let Some(cover) = cover {
        comments
            .insert_picture(cover.picture.clone(), Some(cover.information))
            .map_err(io::Error::other)?;
    }
    Ok(comments)
}

// ID3v2.3 forbids UTF-8, so text is UTF-16 throughout
// lofty discards a v2.4-only frame on a v2.3 save with only a log line, so the date goes in as the timestamp it converts
fn id3v2(tags: &Tags, replaygain: &ReplayGain, cover: Option<&CoverImage>) -> io::Result<Id3v2Tag> {
    let mut tag = Id3v2Tag::new();
    for (id, value) in [
        ("TIT2", tags.title.clone()),
        ("TPE1", tags.artist.clone()),
        ("TPE2", tags.album_artist.clone()),
        ("TALB", tags.album.clone()),
        ("TRCK", of_total(tags.track_number, tags.track_total)),
        ("TPOS", of_total(tags.disc_number, tags.disc_total)),
        ("TCON", tags.genre.clone()),
        ("TPUB", tags.label.clone()),
        ("TBPM", tags.bpm.map(|bpm| format!("{:.0}", bpm.round()))),
        ("TCMP", tags.compilation.then(|| "1".to_owned())),
        ("TSRC", tags.isrc.clone()),
    ] {
        if let (Some(value), Ok(id)) = (value, FrameId::new(id)) {
            tag.insert(Frame::Text(TextInformationFrame::new(
                id,
                TextEncoding::UTF16,
                value,
            )));
        }
    }
    if let (Some(date), Ok(id)) = (&tags.date, FrameId::new("TDRC")) {
        let timestamp: Timestamp = date
            .parse()
            .map_err(|error| caller::error(format!("date {date}: {error}")))?;
        tag.insert(Frame::Timestamp(TimestampFrame::new(
            id,
            TextEncoding::UTF16,
            timestamp,
        )));
    }
    if let Some(catalog_number) = &tags.catalog_number {
        tag.insert(Frame::UserText(ExtendedTextFrame::new(
            TextEncoding::UTF16,
            "CATALOGNUMBER".to_owned(),
            catalog_number.clone(),
        )));
    }
    if let (Some(url), Ok(id)) = (&tags.url, FrameId::new("WOAF")) {
        tag.insert(Frame::Url(UrlLinkFrame::new(id, url.clone())));
    }
    if let Some(comment) = &tags.comment {
        tag.insert(Frame::Comment(CommentFrame::new(
            TextEncoding::UTF16,
            *b"eng",
            String::new(),
            comment.clone(),
        )));
    }
    for (key, value) in replaygain_fields(replaygain) {
        tag.insert(Frame::UserText(ExtendedTextFrame::new(
            TextEncoding::UTF16,
            key.to_owned(),
            value,
        )));
    }
    // Engine Prime fails on a UTF-16 picture description, which lofty writes by default
    if let Some(cover) = cover {
        tag.insert(Frame::Picture(AttachedPictureFrame::new(
            TextEncoding::Latin1,
            cover.picture.clone(),
        )));
    }
    Ok(tag)
}

fn of_total(number: Option<u32>, total: Option<u32>) -> Option<String> {
    match (number, total) {
        (Some(number), Some(total)) => Some(format!("{number}/{total}")),
        (Some(number), None) => Some(number.to_string()),
        (None, Some(_) | None) => None,
    }
}

// ffmpeg's MP4 muxer maps these keys to iTunes atoms
fn mp4_metadata(tags: &Tags) -> Vec<(&'static str, String)> {
    let mut metadata = Vec::new();
    for (key, value) in [
        ("title", tags.title.clone()),
        ("artist", tags.artist.clone()),
        ("album_artist", tags.album_artist.clone()),
        ("album", tags.album.clone()),
        ("track", of_total(tags.track_number, tags.track_total)),
        ("disc", of_total(tags.disc_number, tags.disc_total)),
        ("date", tags.date.clone()),
    ] {
        if let Some(value) = value {
            metadata.push((key, value));
        }
    }
    metadata
}

// ffmpeg writes no download tags, so lofty's are the only ones
fn encode(
    base: &Path,
    aiff: Option<&Path>,
    mp3: Option<&Path>,
    policy: &DerivePolicy,
) -> io::Result<u64> {
    let (mut decoder, spec) = decode::open_known(base)?;
    let bitexact = ["-fflags", "+bitexact", "-flags:a", "+bitexact"];
    let mut args = RawInput {
        pcm: Pcm::S16,
        rate: spec.rate,
        channels: spec.channels,
        log: Log::Error,
        simd: Simd::On,
    }
    .args();
    if let Some(aiff) = aiff {
        args.extend(
            [
                "-map",
                "0:a",
                "-c:a",
                policy.aiff.codec,
                "-write_id3v2",
                "0",
            ]
            .map(str::to_owned),
        );
        args.extend(bitexact.map(str::to_owned));
        args.extend(["-f".to_owned(), "aiff".to_owned(), "-y".to_owned()]);
        args.push(aiff.to_string_lossy().into_owned());
    }
    if let Some(mp3) = mp3 {
        args.extend(
            [
                "-map",
                "0:a",
                "-c:a",
                "libmp3lame",
                "-b:a",
                &format!("{}k", policy.mp3.bitrate_kbps),
                "-compression_level",
                &policy.mp3.quality.to_string(),
                "-id3v2_version",
                "0",
                "-write_id3v1",
                "0",
                "-write_xing",
                "1",
            ]
            .map(str::to_owned),
        );
        args.extend(bitexact.map(str::to_owned));
        args.extend(["-f".to_owned(), "mp3".to_owned(), "-y".to_owned()]);
        args.push(mp3.to_string_lossy().into_owned());
    }
    run_piped(
        FFMPEG,
        &args,
        |stdin| decoder.write_s16(stdin),
        |stdout| io::copy(stdout, &mut io::sink()).map(|_| ()),
    )?;
    Ok(decoder.frames())
}

const MP3_FRAME_SAMPLES: u64 = 1152;
// From the Info tag's flags: frame count, byte count, seek table, quality
const XING_FIELDS: [(u32, usize); 4] = [(1, 4), (2, 4), (4, 100), (8, 4)];
const LAME_DELAY_PADDING: usize = 21;
const LAME_TAG_CRC: usize = 34;
// A 320 kbps frame at 44.1 kHz, which holds the Info tag
const INFO_FRAME_BYTES: usize = 1044;

// ffmpeg 8.1's mp3 muxer writes a padding 1 to 46 samples short when the length falls that far past a frame boundary
// The LAME tag's own CRC covers the frame up to it, so it is recomputed after the fix
fn correct_lame_padding(mp3: &Path, frames: u64) -> io::Result<()> {
    let mut file = fs::OpenOptions::new().read(true).write(true).open(mp3)?;
    let mut bytes = vec![0_u8; INFO_FRAME_BYTES];
    file.read_exact(&mut bytes)?;
    let malformed = || io::Error::other("MP3 has no LAME Info tag where ffmpeg writes one");
    let info = bytes
        .get(..64)
        .and_then(|head| head.windows(4).position(|window| window == b"Info"))
        .ok_or_else(malformed)?;
    let read_u32 = |bytes: &[u8], at: usize| {
        bytes
            .get(at..at + 4)
            .and_then(|field| <[u8; 4]>::try_from(field).ok())
            .map(u32::from_be_bytes)
    };
    let flags = read_u32(&bytes, info + 4).ok_or_else(malformed)?;
    if flags & 1 == 0 {
        return Err(malformed());
    }
    let mp3_frames = u64::from(read_u32(&bytes, info + 8).ok_or_else(malformed)?);
    let lame = info
        + 8
        + XING_FIELDS
            .iter()
            .filter(|(flag, _)| flags & flag != 0)
            .map(|(_, size)| size)
            .sum::<usize>();
    let at = lame + LAME_DELAY_PADDING;
    let [high, middle, _] = bytes
        .get(at..at + 3)
        .and_then(|field| <[u8; 3]>::try_from(field).ok())
        .ok_or_else(malformed)?;
    let delay = (u16::from(high) << 4) | (u16::from(middle) >> 4);
    let padding = (mp3_frames * MP3_FRAME_SAMPLES)
        .checked_sub(u64::from(delay) + frames)
        .and_then(|padding| u16::try_from(padding).ok())
        .filter(|padding| *padding < 1 << 12)
        .ok_or_else(|| io::Error::other("MP3 frame count cannot hold the samples fed"))?;
    let [padding_high, padding_low] = padding.to_be_bytes();
    bytes
        .get_mut(at..at + 3)
        .ok_or_else(malformed)?
        .copy_from_slice(&[high, (middle & 0xf0) | padding_high, padding_low]);
    let crc = crc16_ansi(bytes.get(..lame + LAME_TAG_CRC).ok_or_else(malformed)?);
    bytes
        .get_mut(lame + LAME_TAG_CRC..lame + LAME_TAG_CRC + 2)
        .ok_or_else(malformed)?
        .copy_from_slice(&crc.to_be_bytes());
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&bytes)
}

// CRC-16/ARC, reflected 0x8005 from zero, as LAME and ffmpeg compute the Info tag's
fn crc16_ansi(data: &[u8]) -> u16 {
    let mut crc = 0_u16;
    for byte in data {
        crc ^= u16::from(*byte);
        for _ in 0..8 {
            crc = if crc & 1 == 0 {
                crc >> 1
            } else {
                (crc >> 1) ^ 0xa001
            };
        }
    }
    crc
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tags(date: &str, bpm: f64) -> Tags {
        Tags {
            date: Some(date.to_owned()),
            bpm: Some(bpm),
            label: Some("Ektoplazm".to_owned()),
            track_number: Some(3),
            track_total: Some(9),
            disc_number: Some(1),
            disc_total: Some(2),
            compilation: true,
            ..Tags::default()
        }
    }

    fn replaygain() -> ReplayGain {
        ReplayGain {
            track_gain: Some("-6.00 dB".to_owned()),
            ..ReplayGain::default()
        }
    }

    // Frame by frame as ID3v2.3 lays them out: a 4-byte id, a plain big-endian size and 2 flag bytes
    fn id3v23_frames(tags: &Tags, cover: Option<&CoverImage>) -> Vec<(String, Vec<u8>)> {
        let mut bytes = Vec::new();
        id3v2(tags, &replaygain(), cover)
            .unwrap()
            .dump_to(&mut bytes, WriteOptions::new().use_id3v23(true))
            .unwrap();
        assert_eq!(&bytes[..4], b"ID3\x03");
        let mut frames = Vec::new();
        let mut at = 10;
        while at + 10 <= bytes.len() && bytes[at] != 0 {
            let size = u32::from_be_bytes(bytes[at + 4..at + 8].try_into().unwrap()) as usize;
            let id = String::from_utf8(bytes[at..at + 4].to_vec()).unwrap();
            frames.push((id, bytes[at + 10..at + 10 + size].to_vec()));
            at += 10 + size;
        }
        frames
    }

    fn text(frames: &[(String, Vec<u8>)], id: &str) -> Option<String> {
        let (_, body) = frames.iter().find(|(frame, _)| frame == id)?;
        assert_eq!(body[0], 1, "{id} is UTF-16");
        let units: Vec<u16> = body[3..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|pair| u16::from_le_bytes(*pair))
            .take_while(|unit| *unit != 0)
            .collect();
        Some(String::from_utf16(&units).unwrap())
    }

    #[test]
    fn a_bare_year_writes_tyer_alone_in_id3v23_and_date_in_flac() {
        let tags = tags("2012", 128.0);
        let frames = id3v23_frames(&tags, None);
        assert_eq!(text(&frames, "TYER").as_deref(), Some("2012"));
        assert_eq!(text(&frames, "TDAT"), None);
        let comments = vorbis_comments(&tags, &replaygain(), None).unwrap();
        assert_eq!(comments.get("DATE"), Some("2012"));

        let frames = id3v23_frames(&self::tags("2012-05-01", 128.0), None);
        assert_eq!(text(&frames, "TYER").as_deref(), Some("2012"));
        assert_eq!(text(&frames, "TDAT").as_deref(), Some("0105"));
    }

    #[test]
    fn a_fractional_bpm_keeps_its_decimals_in_flac_and_rounds_half_up_in_tbpm() {
        let tags = tags("2012", 135.5);
        assert_eq!(
            text(&id3v23_frames(&tags, None), "TBPM").as_deref(),
            Some("136")
        );
        let comments = vorbis_comments(&tags, &replaygain(), None).unwrap();
        assert_eq!(comments.get("BPM"), Some("135.5"));
    }

    #[test]
    fn flac_carries_both_label_fields_and_both_total_pairs_and_no_reference_loudness() {
        let comments = vorbis_comments(&tags("2012", 128.0), &replaygain(), None).unwrap();
        for (key, value) in [
            ("LABEL", "Ektoplazm"),
            ("ORGANIZATION", "Ektoplazm"),
            ("TRACKTOTAL", "9"),
            ("TOTALTRACKS", "9"),
            ("DISCTOTAL", "2"),
            ("TOTALDISCS", "2"),
            ("COMPILATION", "1"),
            ("REPLAYGAIN_TRACK_GAIN", "-6.00 dB"),
        ] {
            assert_eq!(comments.get(key), Some(value), "{key}");
        }
        assert_eq!(comments.get("REPLAYGAIN_REFERENCE_LOUDNESS"), None);
        let frames = id3v23_frames(&tags("2012", 128.0), None);
        assert_eq!(text(&frames, "TCMP").as_deref(), Some("1"));
    }

    #[test]
    fn the_cover_s_description_is_empty_latin_1() {
        let cover = CoverImage {
            picture: Picture::unchecked(vec![0xff, 0xd8, 0xff, 0xd9])
                .pic_type(PictureType::CoverFront)
                .mime_type(MimeType::Jpeg)
                .build(),
            information: PictureInformation::default(),
        };
        let frames = id3v23_frames(&Tags::default(), Some(&cover));
        let (_, body) = frames.iter().find(|(id, _)| id == "APIC").unwrap();
        assert_eq!(body[0], 0, "Latin-1");
        assert_eq!(&body[1..12], b"image/jpeg\0");
        assert_eq!(body[12], 3, "front cover");
        assert_eq!(body[13], 0, "empty description");
        assert_eq!(&body[14..], [0xff, 0xd8, 0xff, 0xd9]);
    }
}
