use std::collections::BTreeSet;
use std::fmt::Display;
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
use crate::decode::{self, Source};
use crate::fault;
use crate::ffmpeg::{FFMPEG, Log, Pcm, RawInput, Simd};
use crate::measure::loudness::Reading;
use crate::output::{self, OutputFile};
use crate::policy::{self, DerivePolicy, STREAM_BITRATES_KBPS, StreamPolicy};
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
    pub(crate) renditions: Vec<Request>,
    #[serde(default)]
    pub(crate) tags: Tags,
    pub(crate) track_loudness: Option<Loudness>,
    pub(crate) album_loudness: Option<Loudness>,
    pub(crate) cover: Option<Cover>,
}

impl Job {
    pub(crate) fn policy(&self, compiled: &DerivePolicy) -> io::Result<DerivePolicy> {
        let mut policy = *compiled;
        for request in &self.renditions {
            let Request::Stream { bitrate_kbps } = request else {
                continue;
            };
            let Some(stream) = policy::stream(*bitrate_kbps) else {
                return Err(fault::caller(format!(
                    "stream bitrate_kbps {bitrate_kbps} is not one of {STREAM_BITRATES_KBPS:?}"
                )));
            };
            policy.stream = Some(stream);
        }
        Ok(policy)
    }
}

// Braces on every variant, because serde lets unknown fields through on a unit variant
#[derive(Deserialize, JsonSchema, Clone, Copy)]
#[serde(tag = "rendition", rename_all = "snake_case", deny_unknown_fields)]
pub(crate) enum Request {
    Stream {
        #[schemars(extend("enum" = STREAM_BITRATES_KBPS))]
        bitrate_kbps: u32,
    },
    Flac {},
    Aiff {},
    Mp3 {},
}

impl Request {
    fn rendition(self) -> Rendition {
        match self {
            Self::Stream { .. } => Rendition::Stream,
            Self::Flac {} => Rendition::Flac,
            Self::Aiff {} => Rendition::Aiff,
            Self::Mp3 {} => Rendition::Mp3,
        }
    }
}

// Declared in the order the manifest lists what was made
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Rendition {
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

    fn name(self) -> &'static str {
        match self {
            Self::Stream => "stream",
            Self::Flac => "flac",
            Self::Aiff => "aiff",
            Self::Mp3 => "mp3",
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
    #[schemars(extend("exclusiveMinimum" = 0))]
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

// The FLAC picture block records the pixel size; the caller passes it, so no image parser runs here
#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Cover {
    pub(crate) path: PathBuf,
    #[schemars(range(min = 1))]
    pub(crate) width: u32,
    #[schemars(range(min = 1))]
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
    check_downloads_only(job, &wanted)?;
    check_tags(&job.tags, &wanted)?;
    let (_, base_sha256) = output::hash(&mut Source::of(caller::open_regular(base)?)?)?;
    if base_sha256 != job.base_sha256 {
        return Err(fault::caller(format!(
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
    let stream_metadata = mp4_metadata(&job.tags);
    let replaygain = replaygain(job);
    let tagging = Tagging {
        id3: id3v2(&job.tags, &replaygain, cover.as_ref())?,
        vorbis: vorbis_comments(&job.tags, &replaygain, cover.as_ref())?,
    };
    if wanted.contains(&Rendition::Aiff) {
        check_aiff_fits(base, &tagging.id3)?;
    }
    fs::create_dir_all(out)?;

    let (stream, downloads) = thread::scope(|scope| {
        let stream = policy
            .stream
            .as_ref()
            .map(|settings| scope.spawn(|| make_stream(base, out, settings, &stream_metadata)));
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

fn make_stream(
    base: &Path,
    out: &Path,
    policy: &StreamPolicy,
    metadata: &[(&str, String)],
) -> io::Result<Stream> {
    progress::stage(Stage::Stream, || stream::make(base, out, policy, metadata))
}

fn selection(renditions: &[Request]) -> io::Result<BTreeSet<Rendition>> {
    let wanted: BTreeSet<Rendition> = renditions
        .iter()
        .map(|request| request.rendition())
        .collect();
    if wanted.is_empty() {
        return Err(fault::caller("the job names no renditions"));
    }
    if wanted.len() != renditions.len() {
        return Err(fault::caller("the job names a rendition twice"));
    }
    Ok(wanted)
}

fn check_downloads_only(job: &Job, wanted: &BTreeSet<Rendition>) -> io::Result<()> {
    if wanted
        .iter()
        .any(|rendition| *rendition != Rendition::Stream)
    {
        return Ok(());
    }
    for (name, is_set) in [
        ("cover", job.cover.is_some()),
        ("track_loudness", job.track_loudness.is_some()),
        ("album_loudness", job.album_loudness.is_some()),
    ] {
        if is_set {
            return Err(fault::caller(format!(
                "{name} goes only into downloads, and the job names none"
            )));
        }
    }
    Ok(())
}

fn check_tags(tags: &Tags, wanted: &BTreeSet<Rendition>) -> io::Result<()> {
    for (name, value) in [
        ("title", &tags.title),
        ("artist", &tags.artist),
        ("album_artist", &tags.album_artist),
        ("album", &tags.album),
        ("date", &tags.date),
        ("genre", &tags.genre),
        ("label", &tags.label),
        ("catalog_number", &tags.catalog_number),
        ("isrc", &tags.isrc),
        ("url", &tags.url),
        ("comment", &tags.comment),
    ] {
        let Some(value) = value else {
            continue;
        };
        if value.is_empty() {
            return Err(fault::caller(format!("{name} is empty")));
        }
        if value.contains('\0') {
            return Err(fault::caller(format!("{name} holds a NUL")));
        }
    }
    if let Some(date) = &tags.date {
        read_date(date)?;
    }
    if let Some(bpm) = tags.bpm
        && !(bpm.is_finite() && bpm > 0.0)
    {
        return Err(fault::caller(format!("bpm {bpm}")));
    }
    for rendition in wanted {
        let lost = match rendition {
            Rendition::Flac => None,
            Rendition::Stream => lost_in_mp4(tags),
            Rendition::Aiff | Rendition::Mp3 => lost_in_id3v23(tags),
        };
        if let Some(lost) = lost {
            return Err(fault::caller(format!(
                "the {} cannot hold {lost}",
                rendition.name()
            )));
        }
    }
    Ok(())
}

// lofty stops without an error at the first part it cannot read, so the date must print back as it was given
fn read_date(date: &str) -> io::Result<Timestamp> {
    let refused = |reason: &dyn Display| fault::caller(format!("date {date}: {reason}"));
    let timestamp: Timestamp = date.parse().map_err(|error| refused(&error))?;
    let in_range = timestamp.year >= 1000
        && timestamp
            .month
            .is_none_or(|month| (1..=12).contains(&month))
        && timestamp.day.is_none_or(|day| (1..=31).contains(&day))
        && timestamp.hour.is_none_or(|hour| hour < 24)
        && timestamp.minute.is_none_or(|minute| minute < 60)
        && timestamp.second.is_none_or(|second| second < 60);
    if !in_range || timestamp.to_string() != date {
        return Err(refused(&"not YYYY[-MM[-DD[THH[:MM[:SS]]]]]"));
    }
    Ok(timestamp)
}

// Every field is named, so a new tag does not compile until its place in the MP4 is decided
fn lost_in_mp4(tags: &Tags) -> Option<String> {
    let Tags {
        title: _,
        artist: _,
        album_artist: _,
        album: _,
        date: _,
        track_number,
        track_total,
        disc_number,
        disc_total,
        genre,
        label,
        catalog_number,
        bpm,
        compilation,
        isrc,
        url,
        comment,
    } = tags;
    for (name, is_set) in [
        ("genre", genre.is_some()),
        ("label", label.is_some()),
        ("catalog_number", catalog_number.is_some()),
        ("bpm", bpm.is_some()),
        ("compilation", *compilation),
        ("isrc", isrc.is_some()),
        ("url", url.is_some()),
        ("comment", comment.is_some()),
    ] {
        if is_set {
            return Some(name.to_owned());
        }
    }
    // The atoms hold 16 bits and read 0 as unset, and ffmpeg wraps a larger number
    for (name, value) in [
        ("track_number", track_number),
        ("track_total", track_total),
        ("disc_number", disc_number),
        ("disc_total", disc_total),
    ] {
        if let Some(value) = value
            && !(1..=u32::from(u16::MAX)).contains(value)
        {
            return Some(format!("{name} {value}, only 1 to {}", u16::MAX));
        }
    }
    total_alone(tags)
}

fn lost_in_id3v23(tags: &Tags) -> Option<String> {
    // TDAT holds a day and month together, and TIME an hour and minute
    if let Some(date) = &tags.date
        && let Ok(timestamp) = read_date(date)
    {
        let cuts_day = timestamp.month.is_some() && timestamp.day.is_none();
        let cuts_minute = timestamp.hour.is_some() && timestamp.minute.is_none();
        if cuts_day || cuts_minute || timestamp.second.is_some() {
            return Some(format!("date {date}, only a year, a day or a minute"));
        }
    }
    // lofty rewrites these as the numbered genres ID3v2.3 writes in parentheses
    if let Some(genre) = &tags.genre
        && (genre.starts_with('(')
            || genre.parse::<u8>().is_ok()
            || matches!(genre.as_str(), "RX" | "CR"))
    {
        return Some(format!("genre {genre}, which reads as a genre code"));
    }
    // WOAF is Latin-1, and lofty writes `?` for anything outside it
    if let Some(url) = &tags.url
        && url.chars().any(|character| u32::from(character) > 0xff)
    {
        return Some(format!("url {url}, only Latin-1"));
    }
    if let Some(bpm) = tags.bpm
        && bpm.round() < 1.0
    {
        return Some(format!("bpm {bpm}, which rounds to 0"));
    }
    total_alone(tags)
}

fn total_alone(tags: &Tags) -> Option<String> {
    for (name, number, total) in [
        ("track", tags.track_number, tags.track_total),
        ("disc", tags.disc_number, tags.disc_total),
    ] {
        if number.is_none() && total.is_some() {
            return Some(format!("{name}_total without {name}_number"));
        }
    }
    None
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

    if flac {
        copy_contents(base, &partial(Rendition::Flac))?;
        tagging
            .vorbis
            .save_to_path(partial(Rendition::Flac), WriteOptions::new())
            .map_err(|error| fault::from_chain(&error))?;
    }
    if aiff {
        let mut file = fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(partial(Rendition::Aiff))?;
        append_id3_chunk(&mut file, &tagging.id3)?;
    }
    if mp3 {
        tagging
            .id3
            .save_to_path(partial(Rendition::Mp3), id3_options())
            .map_err(|error| fault::from_chain(&error))?;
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

// `fs::copy` takes the mode too, and lofty cannot tag a copy made read-only
fn copy_contents(from: &Path, to: &Path) -> io::Result<()> {
    let mut source = fs::File::open(from)?;
    let mut copy = fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(to)?;
    io::copy(&mut source, &mut copy).map(drop)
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
    if cover.width == 0 || cover.height == 0 {
        return Err(fault::caller(format!(
            "cover is {}x{} pixels",
            cover.width, cover.height
        )));
    }
    let mut file = caller::open(&cover.path)?;
    let bytes = file.metadata()?.len();
    if bytes > policy.cover_max_bytes {
        return Err(fault::caller(format!(
            "cover is {bytes} bytes, over {}",
            policy.cover_max_bytes
        )));
    }
    let mut data = Vec::new();
    file.read_to_end(&mut data)
        .map_err(|error| fault::read_failed(&cover.path, &error))?;
    if !data.starts_with(JPEG_MAGIC) {
        return Err(fault::caller("cover is not a JPEG"));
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

fn id3_options() -> WriteOptions {
    WriteOptions::new().use_id3v23(true)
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
        let timestamp = read_date(date)?;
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

const IFF_CHUNK_HEADER: u64 = 8;
// What ffmpeg writes ahead of the samples: FORM, COMM and SSND's own header
const AIFF_HEADER_BYTES: u64 = 54;
const AIFF_SAMPLE_BYTES: u64 = 2;

fn check_aiff_fits(base: &Path, tag: &Id3v2Tag) -> io::Result<()> {
    let (decoder, spec) = decode::open_known(base)?;
    let Some(frames) = decoder.claimed_frames() else {
        return Err(io::Error::other("base states no frame count"));
    };
    let mut id3 = Vec::new();
    tag.dump_to(&mut id3, id3_options())
        .map_err(|error| fault::from_chain(&error))?;
    if id3_chunk_sizes(aiff_length(frames, spec.channels), id3.len()).is_none() {
        return Err(fault::caller(format!(
            "aiff: {frames} frames with their tags pass AIFF's 4 GiB"
        )));
    }
    Ok(())
}

fn aiff_length(frames: u64, channels: usize) -> u64 {
    let channels = u64::try_from(channels).unwrap_or(u64::MAX);
    frames
        .saturating_mul(channels)
        .saturating_mul(AIFF_SAMPLE_BYTES)
        .saturating_add(AIFF_HEADER_BYTES)
}

// lofty 0.25.5 reads the whole AIFF into memory to add a chunk, so it is appended here in lofty's layout
fn append_id3_chunk(file: &mut (impl Read + Write + Seek), tag: &Id3v2Tag) -> io::Result<()> {
    let length = file.seek(SeekFrom::End(0))?;
    file.rewind()?;
    let (form, form_size) = chunk_header(file)?;
    let mut form_type = [0_u8; 4];
    file.read_exact(&mut form_type)?;
    if form != *b"FORM" || form_type != *b"AIFF" || form_size + IFF_CHUNK_HEADER != length {
        return Err(io::Error::other(
            "AIFF is not one FORM chunk to the file's end",
        ));
    }
    let mut at = file.stream_position()?;
    while at + IFF_CHUNK_HEADER <= length {
        file.seek(SeekFrom::Start(at))?;
        let (fourcc, size) = chunk_header(file)?;
        if fourcc.eq_ignore_ascii_case(b"ID3 ") {
            return Err(io::Error::other("AIFF already has an ID3 chunk"));
        }
        at += IFF_CHUNK_HEADER + size + size % 2;
    }
    if at != length {
        return Err(io::Error::other("AIFF chunks do not fill the FORM chunk"));
    }

    let mut id3 = Vec::new();
    tag.dump_to(&mut id3, id3_options())
        .map_err(|error| fault::from_chain(&error))?;
    if id3.is_empty() {
        return Ok(());
    }
    let Some((tag_size, new_form_size)) = id3_chunk_sizes(length, id3.len()) else {
        return Err(io::Error::other("AIFF passes 4 GiB with its ID3 chunk"));
    };
    file.seek(SeekFrom::Start(length))?;
    file.write_all(b"ID3 ")?;
    file.write_all(&tag_size.to_be_bytes())?;
    file.write_all(&id3)?;
    // An odd chunk takes a pad byte its size leaves out
    if !tag_size.is_multiple_of(2) {
        file.write_all(&[0])?;
    }
    file.seek(SeekFrom::Start(4))?;
    file.write_all(&new_form_size.to_be_bytes())
}

fn chunk_header(file: &mut impl Read) -> io::Result<([u8; 4], u64)> {
    let mut fourcc = [0_u8; 4];
    let mut size = [0_u8; 4];
    file.read_exact(&mut fourcc)?;
    file.read_exact(&mut size)?;
    Ok((fourcc, u64::from(u32::from_be_bytes(size))))
}

// lofty casts these with `as u32`, which wraps past 4 GiB
fn id3_chunk_sizes(aiff_length: u64, tag_length: usize) -> Option<(u32, u32)> {
    let tag_size = u32::try_from(tag_length).ok()?;
    let form_size =
        u32::try_from(aiff_length + u64::from(tag_size) + u64::from(tag_size % 2)).ok()?;
    Some((tag_size, form_size))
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
            label: Some("Any Label".to_owned()),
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
            .dump_to(&mut bytes, id3_options())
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
            ("LABEL", "Any Label"),
            ("ORGANIZATION", "Any Label"),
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
    fn id3v23_writes_what_it_accepts_unchanged() {
        for genre in ["Psytrance", "Rock (Live)", "300", "Drum & Bass"] {
            let tags = Tags {
                genre: Some(genre.to_owned()),
                date: Some("2012-05-01T12:30".to_owned()),
                url: Some("https://example.com/\u{fc}".to_owned()),
                bpm: Some(0.5),
                ..Tags::default()
            };
            assert_eq!(lost_in_id3v23(&tags), None, "{genre}");
            let frames = id3v23_frames(&tags, None);
            assert_eq!(text(&frames, "TCON").as_deref(), Some(genre));
            assert_eq!(text(&frames, "TDAT").as_deref(), Some("0105"));
            assert_eq!(text(&frames, "TIME").as_deref(), Some("1230"));
            assert_eq!(text(&frames, "TBPM").as_deref(), Some("1"));
            let (_, url) = frames.iter().find(|(id, _)| id == "WOAF").unwrap();
            assert_eq!(url, b"https://example.com/\xfc");
        }
    }

    fn cover() -> CoverImage {
        CoverImage {
            picture: Picture::unchecked(vec![0xff, 0xd8, 0xff, 0xd9])
                .pic_type(PictureType::CoverFront)
                .mime_type(MimeType::Jpeg)
                .build(),
            information: PictureInformation::default(),
        }
    }

    fn aiff() -> Vec<u8> {
        fixture_gen::build("aiff-s16.aiff").unwrap().bytes
    }

    fn appended(aiff: Vec<u8>, tag: &Id3v2Tag) -> io::Result<Vec<u8>> {
        let mut file = io::Cursor::new(aiff);
        append_id3_chunk(&mut file, tag)?;
        Ok(file.into_inner())
    }

    fn append_error(aiff: Vec<u8>) -> String {
        let tag = id3v2(&tags("2012", 128.0), &replaygain(), None).unwrap();
        appended(aiff, &tag).unwrap_err().to_string()
    }

    #[test]
    fn the_appended_id3_chunk_matches_lofty_s_byte_for_byte() {
        let title = Tags {
            title: Some("Any Title".to_owned()),
            ..Tags::default()
        };
        let title_and_artist = Tags {
            title: Some("Any Title".to_owned()),
            artist: Some("An Artist".to_owned()),
            ..Tags::default()
        };
        let cover = cover();
        let mut lengths = Vec::new();
        for (tags, cover) in [
            (&Tags::default(), None),
            (&title, None),
            (&title_and_artist, None),
            (&title, Some(&cover)),
        ] {
            let tag = id3v2(tags, &ReplayGain::default(), cover).unwrap();
            let mut id3 = Vec::new();
            tag.dump_to(&mut id3, id3_options()).unwrap();
            lengths.push(id3.len());

            let mut lofty = io::Cursor::new(aiff());
            tag.save_to(&mut lofty, id3_options()).unwrap();
            assert_eq!(appended(aiff(), &tag).unwrap(), lofty.into_inner());
        }
        assert_eq!(lengths[0], 0, "an empty tag");
        assert!(lengths[1] % 2 == 1 && lengths[2] % 2 == 0, "{lengths:?}");
    }

    #[test]
    fn the_walk_steps_over_an_odd_chunk_s_pad_byte() {
        let mut bytes = aiff();
        bytes.extend_from_slice(b"ANNO\0\0\0\x01x\0");
        let form_size = u32::from_be_bytes(bytes[4..8].try_into().unwrap()) + 10;
        bytes[4..8].copy_from_slice(&form_size.to_be_bytes());
        let tag = id3v2(&tags("2012", 128.0), &replaygain(), None).unwrap();
        let mut lofty = io::Cursor::new(bytes.clone());
        tag.save_to(&mut lofty, id3_options()).unwrap();
        assert_eq!(appended(bytes, &tag).unwrap(), lofty.into_inner());
    }

    #[test]
    fn bytes_past_the_form_chunk_are_an_error() {
        let mut bytes = aiff();
        bytes.extend_from_slice(&[0, 0]);
        assert_eq!(
            append_error(bytes),
            "AIFF is not one FORM chunk to the file's end"
        );
    }

    #[test]
    fn a_form_chunk_of_another_type_is_an_error() {
        let mut bytes = aiff();
        bytes[8..12].copy_from_slice(b"WAVE");
        assert_eq!(
            append_error(bytes),
            "AIFF is not one FORM chunk to the file's end"
        );
    }

    #[test]
    fn a_form_chunk_its_chunks_do_not_fill_is_an_error() {
        let mut bytes = aiff();
        bytes.extend_from_slice(&[0, 0]);
        let form_size = u32::from_be_bytes(bytes[4..8].try_into().unwrap()) + 2;
        bytes[4..8].copy_from_slice(&form_size.to_be_bytes());
        assert_eq!(
            append_error(bytes),
            "AIFF chunks do not fill the FORM chunk"
        );
    }

    #[test]
    fn an_aiff_already_carrying_an_id3_chunk_is_an_error() {
        let tag = id3v2(&tags("2012", 128.0), &replaygain(), None).unwrap();
        let tagged = appended(aiff(), &tag).unwrap();
        assert_eq!(append_error(tagged), "AIFF already has an ID3 chunk");
    }

    #[test]
    fn a_form_size_past_u32_is_refused_rather_than_wrapped() {
        let length = u64::from(u32::MAX) - 100;
        assert_eq!(id3_chunk_sizes(length, 99), Some((99, u32::MAX)));
        assert_eq!(
            id3_chunk_sizes(length + 1, 99),
            None,
            "the pad byte tips it over"
        );
    }

    #[test]
    fn the_longest_aiff_is_the_one_whose_length_fits_32_bits() {
        let longest = (u64::from(u32::MAX) - AIFF_HEADER_BYTES) / 4;
        assert_eq!(longest, 1_073_741_810);
        assert!(id3_chunk_sizes(aiff_length(longest, 2), 0).is_some());
        assert!(id3_chunk_sizes(aiff_length(longest + 1, 2), 0).is_none());
        assert!(id3_chunk_sizes(aiff_length(longest, 2), 1).is_none());
        assert!(id3_chunk_sizes(aiff_length(2 * longest, 1), 0).is_some());
        assert!(id3_chunk_sizes(aiff_length(u64::MAX, 2), 0).is_none());
    }

    #[test]
    fn the_cover_s_description_is_empty_latin_1() {
        let frames = id3v23_frames(&Tags::default(), Some(&cover()));
        let (_, body) = frames.iter().find(|(id, _)| id == "APIC").unwrap();
        assert_eq!(body[0], 0, "Latin-1");
        assert_eq!(&body[1..12], b"image/jpeg\0");
        assert_eq!(body[12], 3, "front cover");
        assert_eq!(body[13], 0, "empty description");
        assert_eq!(&body[14..], [0xff, 0xd8, 0xff, 0xd9]);
    }
}
