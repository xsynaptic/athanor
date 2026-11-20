use std::fs::{self, File};
use std::io::{self, BufReader, Read};
use std::path::Path;

use serde_json::{Value, json};

const MAX_BLOCKS: usize = 512;
const MAX_CHUNKS: usize = 1024;
const MAX_VENDOR_BYTES: u64 = 4096;

// Container structure Symphonia and ffmpeg both read past, kept so odd files can be found again
pub(crate) fn facts(path: &Path) -> Value {
    read_facts(path).unwrap_or_else(|error| json!({ "error": error.to_string() }))
}

fn read_facts(path: &Path) -> io::Result<Value> {
    let file_size = fs::metadata(path)?.len();
    let mut reader = BufReader::new(File::open(path)?);
    let mut magic = [0_u8; 4];
    if read_up_to(&mut reader, &mut magic)? < 4 {
        return Ok(json!({ "format": "short", "file_size": file_size }));
    }
    let mut id3_bytes = 0;
    if magic.starts_with(b"ID3") {
        id3_bytes = skip_id3(&mut reader)?;
        if read_up_to(&mut reader, &mut magic)? < 4 {
            return Ok(
                json!({ "format": "id3_only", "file_size": file_size, "id3_bytes": id3_bytes }),
            );
        }
    }
    let mut facts = match &magic {
        b"fLaC" => flac(&mut reader)?,
        b"RIFF" | b"RF64" | b"BW64" => chunks(&mut reader, file_size, id3_bytes, magic, true)?,
        b"FORM" => chunks(&mut reader, file_size, id3_bytes, magic, false)?,
        _ => json!({ "format": "other", "magic": text(&magic) }),
    };
    if let Some(object) = facts.as_object_mut() {
        object.insert("file_size".into(), file_size.into());
        object.insert("id3_bytes".into(), id3_bytes.into());
    }
    Ok(facts)
}

fn read_up_to(reader: &mut impl Read, buffer: &mut [u8]) -> io::Result<usize> {
    let mut filled = 0;
    while let Some(rest) = buffer.get_mut(filled..) {
        if rest.is_empty() {
            break;
        }
        let read = reader.read(rest)?;
        if read == 0 {
            break;
        }
        filled += read;
    }
    Ok(filled)
}

fn skip(reader: &mut BufReader<File>, bytes: u64) -> io::Result<()> {
    let bytes = i64::try_from(bytes).map_err(io::Error::other)?;
    reader.seek_relative(bytes)
}

fn big_endian(bytes: &[u8], start: usize, length: usize) -> u64 {
    bytes
        .iter()
        .skip(start)
        .take(length)
        .fold(0, |value, byte| (value << 8) | u64::from(*byte))
}

fn little_endian(bytes: &[u8], start: usize, length: usize) -> u64 {
    bytes
        .iter()
        .skip(start)
        .take(length)
        .rev()
        .fold(0, |value, byte| (value << 8) | u64::from(*byte))
}

fn text(bytes: &[u8]) -> String {
    bytes
        .iter()
        .flat_map(|byte| std::ascii::escape_default(*byte))
        .map(char::from)
        .collect()
}

fn skip_id3(reader: &mut BufReader<File>) -> io::Result<u64> {
    let mut header = [0_u8; 6];
    reader.read_exact(&mut header)?;
    let [_revision, flags, size @ ..] = header;
    let size = size
        .iter()
        .fold(0_u64, |value, byte| (value << 7) | u64::from(byte & 0x7f));
    let footer = if flags & 0x10 == 0 { 0 } else { 10 };
    skip(reader, size + footer)?;
    Ok(10 + size + footer)
}

fn flac(reader: &mut BufReader<File>) -> io::Result<Value> {
    let mut blocks = Vec::new();
    let mut streaminfo = Value::Null;
    let mut vendor = Value::Null;
    for _ in 0..MAX_BLOCKS {
        let mut header = [0_u8; 4];
        reader.read_exact(&mut header)?;
        let [first, ..] = header;
        let kind = first & 0x7f;
        let length = big_endian(&header, 1, 3);
        blocks.push(json!([block_name(kind), length]));
        match kind {
            0 if length >= 34 => {
                let mut info = [0_u8; 34];
                reader.read_exact(&mut info)?;
                streaminfo = parse_streaminfo(&info);
                skip(reader, length - 34)?;
            }
            4 if length >= 4 => {
                let mut size = [0_u8; 4];
                reader.read_exact(&mut size)?;
                let take = little_endian(&size, 0, 4)
                    .min(MAX_VENDOR_BYTES)
                    .min(length - 4);
                let mut bytes = Vec::new();
                reader.by_ref().take(take).read_to_end(&mut bytes)?;
                vendor = String::from_utf8_lossy(&bytes).into_owned().into();
                skip(reader, length - 4 - take)?;
            }
            _ => skip(reader, length)?,
        }
        if first & 0x80 != 0 {
            break;
        }
    }
    Ok(json!({ "format": "flac", "blocks": blocks, "streaminfo": streaminfo, "vendor": vendor }))
}

fn block_name(kind: u8) -> String {
    match kind {
        0 => "streaminfo".into(),
        1 => "padding".into(),
        2 => "application".into(),
        3 => "seektable".into(),
        4 => "vorbis_comment".into(),
        5 => "cuesheet".into(),
        6 => "picture".into(),
        other => format!("reserved_{other}"),
    }
}

fn parse_streaminfo(info: &[u8; 34]) -> Value {
    let packed = big_endian(info, 10, 8);
    json!({
        "min_block": big_endian(info, 0, 2),
        "max_block": big_endian(info, 2, 2),
        "min_frame": big_endian(info, 4, 3),
        "max_frame": big_endian(info, 7, 3),
        "sample_rate": packed >> 44,
        "channels": ((packed >> 41) & 0x7) + 1,
        "bits": ((packed >> 36) & 0x1f) + 1,
        "total_samples": packed & 0xf_ffff_ffff,
        "md5_zero": info.iter().skip(18).all(|byte| *byte == 0),
    })
}

fn chunks(
    reader: &mut BufReader<File>,
    file_size: u64,
    offset: u64,
    magic: [u8; 4],
    little: bool,
) -> io::Result<Value> {
    let number = |bytes: &[u8], start, length| {
        if little {
            little_endian(bytes, start, length)
        } else {
            big_endian(bytes, start, length)
        }
    };
    let mut header = [0_u8; 8];
    reader.read_exact(&mut header)?;
    let declared = number(&header, 0, 4);
    let mut position = offset + 12;
    let mut listed = Vec::new();
    let mut fmt = Value::Null;
    let mut past_eof = Value::Null;
    let mut trailing = 0;
    for _ in 0..MAX_CHUNKS {
        if position + 8 > file_size {
            trailing = file_size - position.min(file_size);
            break;
        }
        let mut chunk = [0_u8; 8];
        reader.read_exact(&mut chunk)?;
        let id = text(chunk.get(..4).unwrap_or_default());
        let size = number(&chunk, 4, 4);
        listed.push(json!([id, size]));
        let mut consumed = 0;
        if little && id == "fmt " {
            let mut body = vec![0_u8; usize::try_from(size.min(40)).unwrap_or(0)];
            reader.read_exact(&mut body)?;
            fmt = parse_fmt(&body);
            consumed = size.min(40);
        }
        let end = position + 8 + size;
        if end > file_size {
            past_eof = json!({ "id": id, "end": end });
            break;
        }
        let padded = size + (size & 1);
        skip(reader, padded - consumed)?;
        position += 8 + padded;
    }
    Ok(json!({
        "format": text(&magic).to_lowercase(),
        "form_type": text(header.get(4..).unwrap_or_default()),
        "declared_size": declared,
        "size_matches": declared + 8 == file_size - offset,
        "chunks": listed,
        "fmt": fmt,
        "chunk_past_eof": past_eof,
        "trailing_bytes": trailing,
    }))
}

fn parse_fmt(body: &[u8]) -> Value {
    let tag = little_endian(body, 0, 2);
    let mut fmt = json!({
        "tag": tag,
        "channels": little_endian(body, 2, 2),
        "sample_rate": little_endian(body, 4, 4),
        "block_align": little_endian(body, 12, 2),
        "bits": little_endian(body, 14, 2),
    });
    if let (true, Some(object)) = (tag == 0xfffe && body.len() >= 26, fmt.as_object_mut()) {
        object.insert("valid_bits".into(), little_endian(body, 18, 2).into());
        object.insert("channel_mask".into(), little_endian(body, 20, 4).into());
        object.insert("subformat".into(), little_endian(body, 24, 2).into());
    }
    fmt
}
