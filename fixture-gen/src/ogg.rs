use crate::Error;

const MAPPING: &[u8] = b"\x7fFLAC\x01\x00\x00\x01fLaC";
const STREAMINFO_BYTES: usize = 34;
const LAST_BLOCK_VORBIS_COMMENT: u8 = 0x84;
const VENDOR: &[u8] = b"athanor fixture";
const SERIAL: u32 = 0x6174_6861;
const FIRST_PAGE: u8 = 2;
const LAST_PAGE: u8 = 4;

pub(crate) struct Packet {
    pub(crate) bytes: Vec<u8>,
    pub(crate) frames: usize,
}

pub(crate) fn ogg_flac(streaminfo: &[u8], packets: &[Packet]) -> Result<Vec<u8>, Error> {
    let mut identification = MAPPING.to_vec();
    identification.extend(u32::try_from(STREAMINFO_BYTES)?.to_be_bytes());
    identification.extend(
        streaminfo
            .get(..STREAMINFO_BYTES)
            .ok_or("STREAMINFO is cut short")?,
    );

    let mut comment = u32::try_from(VENDOR.len())?.to_le_bytes().to_vec();
    comment.extend(VENDOR);
    comment.extend(0_u32.to_le_bytes());
    let mut comment_block = u32::try_from(comment.len())?.to_be_bytes().to_vec();
    if let Some(kind) = comment_block.first_mut() {
        *kind = LAST_BLOCK_VORBIS_COMMENT;
    }
    comment_block.extend(comment);

    let mut file = page(FIRST_PAGE, 0, 0, &identification)?;
    file.extend(page(0, 0, 1, &comment_block)?);
    let mut frames = 0;
    for (index, packet) in packets.iter().enumerate() {
        frames += packet.frames;
        let flags = if index + 1 == packets.len() {
            LAST_PAGE
        } else {
            0
        };
        file.extend(page(
            flags,
            u64::try_from(frames)?,
            u32::try_from(index + 2)?,
            &packet.bytes,
        )?);
    }
    Ok(file)
}

fn page(flags: u8, granule: u64, sequence: u32, packet: &[u8]) -> Result<Vec<u8>, Error> {
    let full_segments = packet.len() / 255;
    let segments = u8::try_from(full_segments + 1)
        .map_err(|error| format!("a packet does not fit one Ogg page: {error}"))?;
    let mut page = b"OggS\0".to_vec();
    page.push(flags);
    page.extend(granule.to_le_bytes());
    page.extend(SERIAL.to_le_bytes());
    page.extend(sequence.to_le_bytes());
    let checksum = page.len()..page.len() + 4;
    page.extend([0; 4]);
    page.push(segments);
    page.resize(page.len() + full_segments, 255);
    page.push(u8::try_from(packet.len() % 255)?);
    page.extend(packet);
    let crc = crc32(&page).to_le_bytes();
    page.get_mut(checksum)
        .ok_or("page has no checksum")?
        .copy_from_slice(&crc);
    Ok(page)
}

// Ogg's CRC-32 is not the common zlib one: same polynomial, but no bit reflection and no final inversion
fn crc32(bytes: &[u8]) -> u32 {
    let mut crc = 0_u32;
    for byte in bytes {
        crc ^= u32::from(*byte) << 24;
        for _ in 0..8 {
            let carry = crc >> 31;
            crc = (crc << 1) ^ (carry * 0x04c1_1db7);
        }
    }
    crc
}
