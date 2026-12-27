use std::io::{self, Read, Seek, SeekFrom};

const LARGE_HEADER: usize = 16;
const HEADER: usize = 8;

// Symphonia keeps every MP4 fragment header in memory and gives no way to see how much, so they are added up here first
// `None` means the file does not start with `ftyp`: Symphonia would look for one further in, and this count could miss what it reads
pub(super) fn header_bytes(
    file: &mut (impl Read + Seek),
    length: u64,
    limit: u64,
) -> io::Result<Option<u64>> {
    let mut offset = past_id3v2(file)?;
    let mut total = 0;
    let mut opened = false;
    while total <= limit {
        file.seek(SeekFrom::Start(offset))?;
        let mut header = Vec::with_capacity(LARGE_HEADER);
        file.take(LARGE_HEADER as u64).read_to_end(&mut header)?;
        let Some((size, kind)) = parse(&header, length.saturating_sub(offset)) else {
            break;
        };
        if !opened && kind != *b"ftyp" {
            return Ok(None);
        }
        opened = true;
        // Other atoms count a little too, so a file of millions of empty ones cannot keep this loop running
        total += if kind == *b"moof" {
            size
        } else {
            LARGE_HEADER as u64
        };
        offset += size;
    }
    Ok(opened.then_some(total))
}

fn parse(header: &[u8], left: u64) -> Option<(u64, [u8; 4])> {
    let (size, rest) = header.split_first_chunk::<4>()?;
    let (kind, rest) = rest.split_first_chunk::<4>()?;
    let size = match u32::from_be_bytes(*size) {
        0 => left,
        1 => u64::from_be_bytes(*rest.first_chunk()?),
        size => u64::from(size),
    };
    (size >= HEADER as u64).then_some((size.min(left), *kind))
}

pub(crate) fn past_id3v2(file: &mut (impl Read + Seek)) -> io::Result<u64> {
    let mut offset = 0_u64;
    loop {
        file.seek(SeekFrom::Start(offset))?;
        let mut head = Vec::with_capacity(10);
        file.take(10).read_to_end(&mut head)?;
        let Some([b'I', b'D', b'3', _, _, flags, size @ ..]) = head.first_chunk::<10>() else {
            return Ok(offset);
        };
        let size = size
            .iter()
            .fold(0_u64, |size, byte| (size << 7) | u64::from(byte & 0x7f));
        let footer = if flags & 0x10 == 0 { 0 } else { 10 };
        offset += 10 + size + footer;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn counted(atoms: &[(&[u8; 4], u32, usize)], limit: u64) -> Option<u64> {
        let mut bytes = Vec::new();
        for (kind, claimed, payload) in atoms {
            bytes.extend(claimed.to_be_bytes());
            bytes.extend(*kind);
            bytes.resize(bytes.len() + payload, 0);
        }
        let length = bytes.len() as u64;
        header_bytes(&mut io::Cursor::new(bytes), length, limit).unwrap()
    }

    #[test]
    fn fragments_count_whole_and_other_atoms_by_their_header() {
        let ftyp = (b"ftyp", 16, 8);
        assert_eq!(counted(&[ftyp, (b"moof", 108, 100)], 999), Some(124));
        assert_eq!(counted(&[ftyp, (b"mdat", 108, 100)], 999), Some(32));
        assert_eq!(
            counted(&[ftyp, (b"mdat", 58, 50), (b"moof", 28, 20)], 999),
            Some(60)
        );
        assert_eq!(counted(&[ftyp, (b"moof", 0, 100)], 999), Some(124));
        assert_eq!(counted(&[ftyp, (b"moof", u32::MAX, 100)], 999), Some(124));
        assert_eq!(counted(&[ftyp, (b"mdat", 7, 100)], 999), Some(16));
        assert_eq!(counted(&[(b"free", 16, 8), ftyp], 999), None);
    }

    #[test]
    fn a_file_of_empty_atoms_ends_the_walk_at_the_limit() {
        let mut atoms = vec![(b"ftyp", 16, 8)];
        atoms.resize(1_000, (b"free", 8, 0));
        assert_eq!(counted(&atoms, 160), Some(176));
    }
}
