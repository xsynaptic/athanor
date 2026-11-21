use crate::Error;
use crate::alac::{AlacStream, FRAMES_PER_PACKET};
use crate::pcm::{Endian, Pcm};

const FLAG_FLOAT: u32 = 1;

pub(crate) fn caf_lpcm(pcm: &Pcm) -> Result<Vec<u8>, Error> {
    caf_lpcm_after(pcm, 0)
}

// Zero-length chunks of a type no reader knows, between the description and the data
pub(crate) fn caf_lpcm_after(pcm: &Pcm, unknown_chunks: usize) -> Result<Vec<u8>, Error> {
    let flags = if pcm.is_float() { FLAG_FLOAT } else { 0 };
    let desc = description(
        pcm,
        *b"lpcm",
        flags,
        u32::from(pcm.block_align()),
        1,
        u32::from(pcm.bits()),
    );
    // Big-endian, the layout afconvert writes when no flag asks for little-endian
    let data = pcm.to_bytes(Endian::Big)?;
    let mut file = header();
    push_chunk(&mut file, *b"desc", &desc)?;
    for _ in 0..unknown_chunks {
        push_chunk(&mut file, *b"junk", &[])?;
    }
    push_data(&mut file, &data)?;
    Ok(file)
}

// afconvert writes 0 bits per channel for ALAC, whose depth lives in the magic cookie
pub(crate) fn caf_alac(pcm: &Pcm, stream: &AlacStream) -> Result<Vec<u8>, Error> {
    caf_alac_claiming(pcm, stream, 0)
}

pub(crate) fn caf_alac_claiming(
    pcm: &Pcm,
    stream: &AlacStream,
    desc_bits: u32,
) -> Result<Vec<u8>, Error> {
    // kAppleLosslessFormatFlag_*BitSourceData
    let flags = match pcm.bits() {
        16 => 1,
        20 => 2,
        24 => 3,
        32 => 4,
        bits => return Err(format!("no ALAC source flag for {bits}-bit data").into()),
    };
    let desc = description(
        pcm,
        *b"alac",
        flags,
        0,
        u32::try_from(FRAMES_PER_PACKET)?,
        desc_bits,
    );

    let packets = i64::try_from(stream.packets.len())?;
    let frames = i64::try_from(pcm.frames())?;
    let remainder = packets * i64::try_from(FRAMES_PER_PACKET)? - frames;
    let mut pakt = Vec::new();
    pakt.extend(packets.to_be_bytes());
    pakt.extend(frames.to_be_bytes());
    pakt.extend(0_i32.to_be_bytes());
    pakt.extend(i32::try_from(remainder)?.to_be_bytes());
    for packet in &stream.packets {
        push_variable_length(&mut pakt, u64::try_from(packet.len())?);
    }

    let mut file = header();
    push_chunk(&mut file, *b"desc", &desc)?;
    push_chunk(&mut file, *b"kuki", &stream.cookie)?;
    push_chunk(&mut file, *b"pakt", &pakt)?;
    push_data(&mut file, &stream.packets.concat())?;
    Ok(file)
}

fn header() -> Vec<u8> {
    let mut file = b"caff".to_vec();
    file.extend(1_u16.to_be_bytes());
    file.extend(0_u16.to_be_bytes());
    file
}

fn description(
    pcm: &Pcm,
    format: [u8; 4],
    flags: u32,
    bytes_per_packet: u32,
    frames_per_packet: u32,
    bits_per_channel: u32,
) -> Vec<u8> {
    let mut desc = Vec::with_capacity(32);
    desc.extend(f64::from(pcm.sample_rate).to_be_bytes());
    desc.extend(format);
    desc.extend(flags.to_be_bytes());
    desc.extend(bytes_per_packet.to_be_bytes());
    desc.extend(frames_per_packet.to_be_bytes());
    desc.extend(u32::from(pcm.channels).to_be_bytes());
    desc.extend(bits_per_channel.to_be_bytes());
    desc
}

fn push_data(out: &mut Vec<u8>, data: &[u8]) -> Result<(), Error> {
    let mut payload = 0_u32.to_be_bytes().to_vec();
    payload.extend(data);
    push_chunk(out, *b"data", &payload)
}

fn push_chunk(out: &mut Vec<u8>, id: [u8; 4], payload: &[u8]) -> Result<(), Error> {
    out.extend(id);
    out.extend(i64::try_from(payload.len())?.to_be_bytes());
    out.extend(payload);
    Ok(())
}

fn push_variable_length(out: &mut Vec<u8>, value: u64) {
    let mut groups = Vec::new();
    let mut rest = value;
    loop {
        let [low, ..] = (rest & 0x7F).to_le_bytes();
        groups.push(low);
        rest >>= 7;
        if rest == 0 {
            break;
        }
    }
    let last = groups.len() - 1;
    for (index, group) in groups.iter().rev().enumerate() {
        out.push(if index < last { group | 0x80 } else { *group });
    }
}
