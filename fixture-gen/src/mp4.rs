use crate::Error;
use crate::alac::{AlacStream, FRAMES_PER_PACKET};
use crate::pcm::Pcm;

const UNITY_MATRIX: [u32; 9] = [0x0001_0000, 0, 0, 0, 0x0001_0000, 0, 0, 0, 0x4000_0000];
const LANGUAGE_UNDETERMINED: u16 = 0x55C4;

// An M4A as iTunes lays it out: ftyp, moov, then every packet in one mdat chunk
pub(crate) fn m4a(pcm: &Pcm, stream: &AlacStream) -> Result<Vec<u8>, Error> {
    let ftyp = atom(
        *b"ftyp",
        &[b"M4A ".as_slice(), &[0; 4], b"M4A mp42isom"].concat(),
    )?;
    let moov_len = moov(pcm, stream, 0)?.len();
    let mdat_payload_offset = u32::try_from(ftyp.len() + moov_len + 8)?;

    let mut file = ftyp;
    file.extend(moov(pcm, stream, mdat_payload_offset)?);
    file.extend(atom(*b"mdat", &stream.packets.concat())?);
    Ok(file)
}

fn moov(pcm: &Pcm, stream: &AlacStream, chunk_offset: u32) -> Result<Vec<u8>, Error> {
    let duration = u32::try_from(pcm.frames())?;
    let timescale = pcm.sample_rate;

    let mut movie_header = vec![0; 8];
    movie_header.extend(timescale.to_be_bytes());
    movie_header.extend(duration.to_be_bytes());
    movie_header.extend(0x0001_0000_u32.to_be_bytes());
    movie_header.extend(0x0100_u16.to_be_bytes());
    movie_header.extend([0; 10]);
    push_matrix(&mut movie_header);
    movie_header.extend([0; 24]);
    movie_header.extend(2_u32.to_be_bytes());

    let mut track_header = vec![0; 8];
    track_header.extend(1_u32.to_be_bytes());
    track_header.extend([0; 4]);
    track_header.extend(duration.to_be_bytes());
    track_header.extend([0; 12]);
    track_header.extend(0x0100_u16.to_be_bytes());
    track_header.extend([0; 2]);
    push_matrix(&mut track_header);
    track_header.extend([0; 8]);

    let mut media_header = vec![0; 8];
    media_header.extend(timescale.to_be_bytes());
    media_header.extend(duration.to_be_bytes());
    media_header.extend(LANGUAGE_UNDETERMINED.to_be_bytes());
    media_header.extend([0; 2]);

    let mut handler = vec![0; 4];
    handler.extend(b"soun");
    handler.extend([0; 12]);
    handler.extend(b"SoundHandler\0");

    let dref = full_atom(
        *b"dref",
        0,
        &[
            1_u32.to_be_bytes().as_slice(),
            &full_atom(*b"url ", 1, &[])?,
        ]
        .concat(),
    )?;

    let stbl = [
        full_atom(*b"stsd", 0, &stsd(pcm, stream)?)?,
        full_atom(*b"stts", 0, &stts(pcm, stream)?)?,
        full_atom(*b"stsc", 0, &stsc(stream)?)?,
        full_atom(*b"stsz", 0, &stsz(stream)?)?,
        full_atom(
            *b"stco",
            0,
            &[1_u32.to_be_bytes(), chunk_offset.to_be_bytes()].concat(),
        )?,
    ]
    .concat();
    let minf = [
        full_atom(*b"smhd", 0, &[0; 4])?,
        atom(*b"dinf", &dref)?,
        atom(*b"stbl", &stbl)?,
    ]
    .concat();
    let mdia = [
        full_atom(*b"mdhd", 0, &media_header)?,
        full_atom(*b"hdlr", 0, &handler)?,
        atom(*b"minf", &minf)?,
    ]
    .concat();
    let trak = [
        full_atom(*b"tkhd", 7, &track_header)?,
        atom(*b"mdia", &mdia)?,
    ]
    .concat();
    atom(
        *b"moov",
        &[
            full_atom(*b"mvhd", 0, &movie_header)?,
            atom(*b"trak", &trak)?,
        ]
        .concat(),
    )
}

fn stsd(pcm: &Pcm, stream: &AlacStream) -> Result<Vec<u8>, Error> {
    // The sample entry's rate is 16.16 fixed point
    let rate = u16::try_from(pcm.sample_rate)
        .map_err(|error| format!("an MP4 sample entry cannot carry this rate: {error}"))?;
    let mut entry = vec![0; 6];
    entry.extend(1_u16.to_be_bytes());
    entry.extend([0; 8]);
    entry.extend(pcm.channels.to_be_bytes());
    entry.extend(pcm.bits().to_be_bytes());
    entry.extend([0; 4]);
    entry.extend(rate.to_be_bytes());
    entry.extend([0; 2]);
    entry.extend(full_atom(*b"alac", 0, &stream.cookie)?);

    let mut stsd = 1_u32.to_be_bytes().to_vec();
    stsd.extend(atom(*b"alac", &entry)?);
    Ok(stsd)
}

fn stts(pcm: &Pcm, stream: &AlacStream) -> Result<Vec<u8>, Error> {
    let full_packets = pcm.frames() / FRAMES_PER_PACKET;
    let last_frames = pcm.frames() % FRAMES_PER_PACKET;
    let mut runs = vec![(full_packets, FRAMES_PER_PACKET)];
    if last_frames > 0 {
        runs.push((1, last_frames));
    }
    if runs.iter().map(|(count, _)| count).sum::<usize>() != stream.packets.len() {
        return Err("packet count does not match the frame count".into());
    }

    let mut stts = u32::try_from(runs.len())?.to_be_bytes().to_vec();
    for (count, frames) in runs {
        stts.extend(u32::try_from(count)?.to_be_bytes());
        stts.extend(u32::try_from(frames)?.to_be_bytes());
    }
    Ok(stts)
}

fn stsc(stream: &AlacStream) -> Result<Vec<u8>, Error> {
    let mut stsc = 1_u32.to_be_bytes().to_vec();
    stsc.extend(1_u32.to_be_bytes());
    stsc.extend(u32::try_from(stream.packets.len())?.to_be_bytes());
    stsc.extend(1_u32.to_be_bytes());
    Ok(stsc)
}

fn stsz(stream: &AlacStream) -> Result<Vec<u8>, Error> {
    let mut stsz = 0_u32.to_be_bytes().to_vec();
    stsz.extend(u32::try_from(stream.packets.len())?.to_be_bytes());
    for packet in &stream.packets {
        stsz.extend(u32::try_from(packet.len())?.to_be_bytes());
    }
    Ok(stsz)
}

fn push_matrix(out: &mut Vec<u8>) {
    for value in UNITY_MATRIX {
        out.extend(value.to_be_bytes());
    }
}

fn atom(kind: [u8; 4], payload: &[u8]) -> Result<Vec<u8>, Error> {
    let mut out = u32::try_from(payload.len() + 8)?.to_be_bytes().to_vec();
    out.extend(kind);
    out.extend(payload);
    Ok(out)
}

fn full_atom(kind: [u8; 4], flags: u32, payload: &[u8]) -> Result<Vec<u8>, Error> {
    atom(
        kind,
        &[(flags & 0x00FF_FFFF).to_be_bytes().as_slice(), payload].concat(),
    )
}
