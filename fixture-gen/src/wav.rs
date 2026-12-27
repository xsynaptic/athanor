use crate::Error;
use crate::pcm::{Endian, Pcm};

const FORMAT_PCM: u16 = 1;
const FORMAT_IEEE_FLOAT: u16 = 3;
const FORMAT_ALAW: u16 = 6;
const FORMAT_MPEG_LAYER_3: u16 = 0x55;
// An MPEG-1 Layer III frame header at 320 kbps, 44.1 kHz, then zeros; nothing decodes it, since the codec alone refuses it
const MP3_FRAME_HEADER: [u8; 4] = [0xff, 0xfb, 0xe0, 0x44];
const MP3_FRAME_BYTES: usize = 1044;
const FORMAT_EXTENSIBLE: u16 = 0xFFFE;
// KSDATAFORMAT_SUBTYPE GUID bytes after the leading format tag
const SUBTYPE_GUID_TAIL: [u8; 14] = [
    0x00, 0x00, 0x00, 0x00, 0x10, 0x00, 0x80, 0x00, 0x00, 0xAA, 0x00, 0x38, 0x9B, 0x71,
];

#[derive(Clone, Copy)]
pub(crate) enum Header {
    Plain,
    Extensible,
    ExtensibleClaiming(u16),
}

pub(crate) fn riff(pcm: &Pcm, header: Header) -> Result<Vec<u8>, Error> {
    wrap(
        &fmt_chunk(pcm, header)?,
        pcm.is_float().then(|| pcm.frames()),
        &pcm.to_bytes(Endian::Little)?,
    )
}

// MPEGLAYER3WAVEFORMAT, as Windows' ACM writes an MP3 inside a WAV
pub(crate) fn mp3(pcm: &Pcm) -> Result<Vec<u8>, Error> {
    let mut fmt = Vec::with_capacity(30);
    fmt.extend(FORMAT_MPEG_LAYER_3.to_le_bytes());
    fmt.extend(pcm.channels.to_le_bytes());
    fmt.extend(pcm.sample_rate.to_le_bytes());
    fmt.extend(40_000_u32.to_le_bytes());
    fmt.extend(1_u16.to_le_bytes());
    fmt.extend(0_u16.to_le_bytes());
    fmt.extend(12_u16.to_le_bytes());
    fmt.extend(1_u16.to_le_bytes());
    fmt.extend(2_u32.to_le_bytes());
    fmt.extend(u16::try_from(MP3_FRAME_BYTES)?.to_le_bytes());
    fmt.extend(1_u16.to_le_bytes());
    fmt.extend(1393_u16.to_le_bytes());
    let mut data = Vec::new();
    for _ in 0..pcm.frames().div_ceil(1152) {
        data.extend(MP3_FRAME_HEADER);
        data.resize(data.len() + MP3_FRAME_BYTES - MP3_FRAME_HEADER.len(), 0);
    }
    wrap(&fmt, None, &data)
}

// G.711 A-law, which Symphonia's WAV reader demuxes; the samples are arbitrary, since the codec alone refuses it
pub(crate) fn alaw(pcm: &Pcm) -> Result<Vec<u8>, Error> {
    let mut fmt = Vec::with_capacity(18);
    fmt.extend(FORMAT_ALAW.to_le_bytes());
    fmt.extend(pcm.channels.to_le_bytes());
    fmt.extend(pcm.sample_rate.to_le_bytes());
    fmt.extend((pcm.sample_rate * u32::from(pcm.channels)).to_le_bytes());
    fmt.extend(pcm.channels.to_le_bytes());
    fmt.extend(8_u16.to_le_bytes());
    fmt.extend(0_u16.to_le_bytes());
    let data = vec![0xd5; pcm.frames() * usize::from(pcm.channels)];
    wrap(&fmt, Some(pcm.frames()), &data)
}

fn wrap(fmt: &[u8], fact_frames: Option<usize>, data: &[u8]) -> Result<Vec<u8>, Error> {
    let mut body = b"WAVE".to_vec();
    push_chunk(&mut body, *b"fmt ", fmt)?;
    if let Some(frames) = fact_frames {
        push_chunk(&mut body, *b"fact", &u32::try_from(frames)?.to_le_bytes())?;
    }
    push_chunk(&mut body, *b"data", data)?;
    let mut file = b"RIFF".to_vec();
    file.extend(u32::try_from(body.len())?.to_le_bytes());
    file.extend(body);
    Ok(file)
}

// EBU Tech 3306: the 32-bit sizes read 0xFFFFFFFF and the real ones live in `ds64`
pub(crate) fn rf64(pcm: &Pcm) -> Result<Vec<u8>, Error> {
    let data = pcm.to_bytes(Endian::Little)?;
    let fmt = fmt_chunk(pcm, Header::Plain)?;
    let ds64_len = 28;
    let riff_len = 4 + (8 + ds64_len) + (8 + fmt.len()) + (8 + data.len());

    let mut ds64 = Vec::with_capacity(ds64_len);
    ds64.extend(u64::try_from(riff_len)?.to_le_bytes());
    ds64.extend(u64::try_from(data.len())?.to_le_bytes());
    ds64.extend(u64::try_from(pcm.frames())?.to_le_bytes());
    ds64.extend(0_u32.to_le_bytes());

    let mut file = b"RF64".to_vec();
    file.extend(u32::MAX.to_le_bytes());
    file.extend(b"WAVE");
    push_chunk(&mut file, *b"ds64", &ds64)?;
    push_chunk(&mut file, *b"fmt ", &fmt)?;
    file.extend(b"data");
    file.extend(u32::MAX.to_le_bytes());
    file.extend(data);
    Ok(file)
}

fn fmt_chunk(pcm: &Pcm, header: Header) -> Result<Vec<u8>, Error> {
    let tag = if pcm.is_float() {
        FORMAT_IEEE_FLOAT
    } else {
        FORMAT_PCM
    };
    let block_align = pcm.block_align();
    let valid_bits = match header {
        Header::Plain | Header::Extensible => pcm.bits(),
        Header::ExtensibleClaiming(bits) => bits,
    };
    let byte_rate = pcm.sample_rate * u32::from(block_align);

    let mut fmt = Vec::with_capacity(40);
    fmt.extend(
        match header {
            Header::Plain => tag,
            Header::Extensible | Header::ExtensibleClaiming(_) => FORMAT_EXTENSIBLE,
        }
        .to_le_bytes(),
    );
    fmt.extend(pcm.channels.to_le_bytes());
    fmt.extend(pcm.sample_rate.to_le_bytes());
    fmt.extend(byte_rate.to_le_bytes());
    fmt.extend(block_align.to_le_bytes());
    fmt.extend((pcm.bytes_per_sample() * 8).to_le_bytes());

    match header {
        Header::Plain if tag == FORMAT_PCM => {}
        Header::Plain => fmt.extend(0_u16.to_le_bytes()),
        Header::Extensible | Header::ExtensibleClaiming(_) => {
            fmt.extend(22_u16.to_le_bytes());
            fmt.extend(valid_bits.to_le_bytes());
            fmt.extend(channel_mask(pcm.channels)?.to_le_bytes());
            fmt.extend(tag.to_le_bytes());
            fmt.extend(SUBTYPE_GUID_TAIL);
        }
    }
    Ok(fmt)
}

fn channel_mask(channels: u16) -> Result<u32, Error> {
    match channels {
        1 => Ok(0x4),
        2 => Ok(0x3),
        _ => Err(format!("no channel mask for {channels} channels").into()),
    }
}

fn push_chunk(out: &mut Vec<u8>, id: [u8; 4], payload: &[u8]) -> Result<(), Error> {
    out.extend(id);
    out.extend(u32::try_from(payload.len())?.to_le_bytes());
    out.extend(payload);
    if payload.len() % 2 == 1 {
        out.push(0);
    }
    Ok(())
}
