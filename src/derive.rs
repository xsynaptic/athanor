use std::fs;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Instant;

use lofty::TextEncoding;
use lofty::config::WriteOptions;
use lofty::id3::v2::{
    CommentFrame, ExtendedTextFrame, Frame, FrameId, Id3v2Tag, TextInformationFrame,
    TimestampFrame, UrlLinkFrame,
};
use lofty::ogg::OggPictureStorage;
use lofty::ogg::tag::VorbisComments;
use lofty::picture::{MimeType, Picture, PictureInformation, PictureType};
use lofty::tag::TagExt;
use lofty::tag::items::Timestamp;
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use symphonia::core::audio::Channels;

use crate::caller;
use crate::measure::loudness::Reading;
use crate::output::{self, OutputFile};
use crate::policy::DerivePolicy;
use crate::probe::{self, Report};
use crate::subprocess::run_piped;

const FFMPEG: &str = "ffmpeg";
// Fixed by ReplayGain 2.0
const REPLAYGAIN_REFERENCE_LUFS: f64 = -18.0;
const JPEG_MAGIC: &[u8] = &[0xff, 0xd8, 0xff];

#[derive(Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(crate) struct Job {
    // As the ingest manifest reports it, so a wrong or damaged object never becomes a download
    pub(crate) base_sha256: String,
    pub(crate) tags: Tags,
    pub(crate) track_loudness: Loudness,
    pub(crate) album_loudness: Option<Loudness>,
    pub(crate) cover: Option<Cover>,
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

#[derive(Serialize, JsonSchema, Clone, Copy)]
#[serde(rename_all = "snake_case")]
#[schemars(rename = "DownloadFormat")]
pub(crate) enum Format {
    Flac,
    Aiff,
    Mp3,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Download {
    pub(crate) format: Format,
    pub(crate) file: OutputFile,
}

#[derive(Serialize, JsonSchema)]
#[schemars(rename = "DeriveTimings")]
pub(crate) struct Timings {
    pub(crate) encode: f64,
    pub(crate) total: f64,
}

#[derive(Serialize, JsonSchema)]
pub(crate) struct Derived {
    pub(crate) downloads: Vec<Download>,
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
    let replaygain = replaygain(job);
    // Built before the encode, so a date the caller got wrong fails before any work
    let id3 = id3v2(&job.tags, &replaygain, cover.as_ref())?;
    fs::create_dir_all(out)?;

    let files = [
        (Format::Flac, "download.flac"),
        (Format::Aiff, "download.aiff"),
        (Format::Mp3, "download.mp3"),
    ];
    let partial = |name: &str| {
        let path = out.join(name);
        path.with_extension(format!("partial.{}", extension(&path)))
    };
    let [(_, flac), (_, aiff), (_, mp3)] = files;

    let encode_started = Instant::now();
    let frames = encode(base, &partial(aiff), &partial(mp3), policy)?;
    correct_lame_padding(&partial(mp3), frames)?;
    let encode_seconds = encode_started.elapsed().as_secs_f64();
    fs::copy(base, partial(flac))?;

    let id3_options = WriteOptions::new().use_id3v23(true);
    id3.save_to_path(partial(aiff), id3_options)
        .map_err(io::Error::other)?;
    id3.save_to_path(partial(mp3), id3_options)
        .map_err(io::Error::other)?;
    vorbis_comments(&job.tags, &replaygain, cover.as_ref())?
        .save_to_path(partial(flac), WriteOptions::new())
        .map_err(io::Error::other)?;

    let mut downloads = Vec::new();
    for (format, name) in files {
        fs::rename(partial(name), out.join(name))?;
        downloads.push(Download {
            format,
            file: OutputFile::read(out, name)?,
        });
    }
    Ok(Derived {
        downloads,
        replaygain,
        seconds: Timings {
            encode: encode_seconds,
            total: started.elapsed().as_secs_f64(),
        },
    })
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
    let album = job.album_loudness.as_ref();
    ReplayGain {
        track_gain: gain(&job.track_loudness),
        track_peak: peak(&job.track_loudness),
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
    if !fields.is_empty() {
        fields.push((
            "REPLAYGAIN_REFERENCE_LOUDNESS",
            format!("{REPLAYGAIN_REFERENCE_LUFS:.2} LUFS"),
        ));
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
        ("DISCNUMBER", number(tags.disc_number)),
        ("DISCTOTAL", number(tags.disc_total)),
        ("DATE", tags.date.clone()),
        ("GENRE", tags.genre.clone()),
        ("LABEL", tags.label.clone()),
        ("CATALOGNUMBER", tags.catalog_number.clone()),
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
    let of_total = |number: Option<u32>, total: Option<u32>| match (number, total) {
        (Some(number), Some(total)) => Some(format!("{number}/{total}")),
        (Some(number), None) => Some(number.to_string()),
        (None, Some(_) | None) => None,
    };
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
    if let Some(cover) = cover {
        tag.insert_picture(cover.picture.clone());
    }
    Ok(tag)
}

// ffmpeg writes no tags, so lofty's are the only ones
fn encode(base: &Path, aiff: &Path, mp3: &Path, policy: &DerivePolicy) -> io::Result<u64> {
    let Some(mut source) = probe::open(base, &mut Report::default())? else {
        return Err(caller::error("base does not open"));
    };
    let (Some(rate), Some(channels)) = (
        source.params.sample_rate,
        source.params.channels.as_ref().map(Channels::count),
    ) else {
        return Err(caller::error("base has no rate or channels"));
    };
    let layout = if channels == 1 { "mono" } else { "stereo" };
    let bitexact = ["-fflags", "+bitexact", "-flags:a", "+bitexact"];
    let mut args: Vec<String> = [
        "-nostdin",
        "-hide_banner",
        "-nostats",
        "-v",
        "error",
        "-f",
        "s16le",
        "-ar",
        &rate.to_string(),
        "-ch_layout",
        layout,
        "-i",
        "pipe:0",
        "-map",
        "0:a",
        "-c:a",
        "pcm_s16be",
        "-write_id3v2",
        "0",
    ]
    .map(str::to_owned)
    .to_vec();
    args.extend(bitexact.map(str::to_owned));
    args.extend(["-f".to_owned(), "aiff".to_owned(), "-y".to_owned()]);
    args.push(aiff.to_string_lossy().into_owned());
    args.extend(
        [
            "-map",
            "0:a",
            "-c:a",
            "libmp3lame",
            "-b:a",
            &format!("{}k", policy.mp3_bitrate_kbps),
            "-compression_level",
            &policy.mp3_quality.to_string(),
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
    let mut frames = 0_u64;
    run_piped(
        FFMPEG,
        &args,
        |stdin| {
            let mut samples: Vec<i16> = Vec::new();
            let mut bytes: Vec<u8> = Vec::new();
            while let Some(buffer) = source.next_buffer().map_err(io::Error::other)? {
                crate::cancel::check()?;
                frames += u64::try_from(buffer.frames()).unwrap_or(u64::MAX);
                buffer.copy_to_vec_interleaved(&mut samples);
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
    Ok(frames)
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
