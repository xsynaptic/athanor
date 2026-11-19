use crate::Error;

const PADDING: usize = 512;

// An ID3v2.3 tag with one title frame and the zero padding taggers leave for later edits
pub(crate) fn id3v2_tag(title: &str) -> Result<Vec<u8>, Error> {
    let mut text = vec![0_u8];
    text.extend(title.bytes());

    let mut frames = b"TIT2".to_vec();
    frames.extend(u32::try_from(text.len())?.to_be_bytes());
    frames.extend([0, 0]);
    frames.extend(text);
    frames.resize(frames.len() + PADDING, 0);

    let mut tag = b"ID3".to_vec();
    tag.extend([3, 0, 0]);
    tag.extend(syncsafe(u32::try_from(frames.len())?)?);
    tag.extend(frames);
    Ok(tag)
}

fn syncsafe(value: u32) -> Result<[u8; 4], Error> {
    if value >= 1 << 28 {
        return Err("ID3v2 tag too large for a syncsafe size".into());
    }
    let byte = |shift: u32| u8::try_from((value >> shift) & 0x7F).unwrap_or(0);
    Ok([byte(21), byte(14), byte(7), byte(0)])
}
