use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use schemars::JsonSchema;
use serde::Serialize;

#[derive(Serialize, JsonSchema, Clone, Copy, Debug)]
pub(crate) struct Edit {
    pub(crate) segment_duration: u64,
    pub(crate) media_time: i64,
}

#[derive(Serialize, JsonSchema, Default)]
#[schemars(rename = "Mp4Facts")]
pub(crate) struct Facts {
    pub(crate) faststart: bool,
    pub(crate) movie_timescale: u32,
    pub(crate) media_timescale: u32,
    pub(crate) edit_list: Vec<Edit>,
    pub(crate) pre_skip: Option<u16>,
    pub(crate) packets: u64,
    pub(crate) packet_frames: u64,
}

// Our own encoder's output, so a malformed box is an internal error rather than a refusal
pub(crate) fn read(path: &Path) -> io::Result<Facts> {
    let mut file = File::open(path)?;
    let length = file.metadata()?.len();
    let mut offset = 0_u64;
    let mut moov = None;
    let mut mdat_seen = false;
    let mut faststart = false;
    while offset < length {
        file.seek(SeekFrom::Start(offset))?;
        let mut header = [0_u8; 16];
        file.read_exact(header.get_mut(..8).unwrap_or_default())?;
        let size = be_u32(&header, 0).unwrap_or(0);
        let kind = header.get(4..8).unwrap_or_default().to_vec();
        let (size, header_length) = match size {
            0 => (length - offset, 8),
            1 => {
                file.read_exact(header.get_mut(8..16).unwrap_or_default())?;
                (be_u64(&header, 8).unwrap_or(0), 16)
            }
            size => (u64::from(size), 8),
        };
        if size < header_length {
            return Err(io::Error::other("MP4 box shorter than its header"));
        }
        if kind == b"moov" {
            let mut body = vec![0_u8; usize::try_from(size - header_length).unwrap_or(0)];
            file.read_exact(&mut body)?;
            faststart = !mdat_seen;
            moov = Some(body);
        }
        if kind == b"mdat" {
            mdat_seen = true;
        }
        offset += size;
    }
    let Some(moov) = moov else {
        return Err(io::Error::other("MP4 has no moov"));
    };
    parse_moov(&moov, faststart)
}

fn parse_moov(moov: &[u8], faststart: bool) -> io::Result<Facts> {
    let missing = |what: &str| io::Error::other(format!("MP4 has no {what}"));
    let movie_header = find(moov, &[b"mvhd"]).ok_or_else(|| missing("mvhd"))?;
    let trak = find(moov, &[b"trak"]).ok_or_else(|| missing("trak"))?;
    let media_header = find(trak, &[b"mdia", b"mdhd"]).ok_or_else(|| missing("mdhd"))?;
    let stbl = find(trak, &[b"mdia", b"minf", b"stbl"]).ok_or_else(|| missing("stbl"))?;
    let mut facts = Facts {
        faststart,
        movie_timescale: timescale(movie_header).ok_or_else(|| missing("movie timescale"))?,
        media_timescale: timescale(media_header).ok_or_else(|| missing("media timescale"))?,
        ..Facts::default()
    };
    if let Some(elst) = find(trak, &[b"edts", b"elst"]) {
        facts.edit_list = edits(elst).ok_or_else(|| missing("readable elst"))?;
    }
    // An audio sample entry's fields run 28 bytes before its child boxes
    facts.pre_skip = find(stbl, &[b"stsd"])
        .and_then(|stsd| stsd.get(8..))
        .and_then(|entries| find(entries, &[b"Opus"]))
        .and_then(|opus| opus.get(28..))
        .and_then(|children| find(children, &[b"dOps"]))
        .and_then(|dops| be_u16(dops, 2));
    let stts = find(stbl, &[b"stts"]).ok_or_else(|| missing("stts"))?;
    let entries = be_u32(stts, 4).ok_or_else(|| missing("stts entries"))?;
    for entry in 0..usize::try_from(entries).unwrap_or(0) {
        let at = 8 + entry * 8;
        let (Some(count), Some(delta)) = (be_u32(stts, at), be_u32(stts, at + 4)) else {
            return Err(missing("complete stts"));
        };
        facts.packets += u64::from(count);
        facts.packet_frames += u64::from(count) * u64::from(delta);
    }
    Ok(facts)
}

fn timescale(header: &[u8]) -> Option<u32> {
    match header.first()? {
        1 => be_u32(header, 20),
        _ => be_u32(header, 12),
    }
}

fn edits(elst: &[u8]) -> Option<Vec<Edit>> {
    let version = *elst.first()?;
    let count = usize::try_from(be_u32(elst, 4)?).ok()?;
    let mut found = Vec::with_capacity(count.min(16));
    for entry in 0..count {
        let edit = if version == 1 {
            let at = 8 + entry * 20;
            Edit {
                segment_duration: be_u64(elst, at)?,
                media_time: i64::from_be_bytes(elst.get(at + 8..at + 16)?.try_into().ok()?),
            }
        } else {
            let at = 8 + entry * 12;
            Edit {
                segment_duration: u64::from(be_u32(elst, at)?),
                media_time: i64::from(i32::from_be_bytes(
                    elst.get(at + 4..at + 8)?.try_into().ok()?,
                )),
            }
        };
        found.push(edit);
    }
    Some(found)
}

fn find<'a>(data: &'a [u8], path: &[&[u8; 4]]) -> Option<&'a [u8]> {
    let (first, rest) = path.split_first()?;
    let body = children(data)
        .into_iter()
        .find(|(kind, _)| kind == *first)
        .map(|(_, body)| body)?;
    if rest.is_empty() {
        return Some(body);
    }
    find(body, rest)
}

fn children(data: &[u8]) -> Vec<([u8; 4], &[u8])> {
    let mut found = Vec::new();
    let mut offset = 0_usize;
    while let Some(size) = be_u32(data, offset) {
        let Some(kind) = data
            .get(offset + 4..offset + 8)
            .and_then(|kind| <[u8; 4]>::try_from(kind).ok())
        else {
            break;
        };
        let (size, header) = match size {
            0 => (data.len() - offset, 8),
            1 => {
                let Some(large) =
                    be_u64(data, offset + 8).and_then(|large| usize::try_from(large).ok())
                else {
                    break;
                };
                (large, 16)
            }
            size => (usize::try_from(size).unwrap_or(usize::MAX), 8),
        };
        let Some(body) = data.get(offset + header..offset.saturating_add(size)) else {
            break;
        };
        found.push((kind, body));
        offset += size;
    }
    found
}

fn be_u16(data: &[u8], at: usize) -> Option<u16> {
    Some(u16::from_be_bytes(data.get(at..at + 2)?.try_into().ok()?))
}

fn be_u32(data: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(data.get(at..at + 4)?.try_into().ok()?))
}

fn be_u64(data: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_be_bytes(data.get(at..at + 8)?.try_into().ok()?))
}
