use std::io;

// etherloom's waveformParams; the flags are pinned there so the worker, tests and player agree
pub(crate) const SAMPLES_PER_PIXEL: u32 = 256;
pub(crate) const BITS: u32 = 8;
pub(crate) const OVERVIEW_BUCKETS: usize = 200;
const V1_HEADER_BYTES: usize = 20;
const FLAG_EIGHT_BIT: u32 = 1;

#[must_use]
pub(crate) fn args(base: &str, dat: &str) -> Vec<String> {
    [
        "-i",
        base,
        "-o",
        dat,
        "--output-format",
        "dat",
        "-z",
        &SAMPLES_PER_PIXEL.to_string(),
        "-b",
        &BITS.to_string(),
        "--amplitude-scale",
        "auto",
    ]
    .map(str::to_owned)
    .to_vec()
}

fn word(dat: &[u8], offset: usize) -> io::Result<[u8; 4]> {
    dat.get(offset..offset + 4)
        .and_then(|bytes| <[u8; 4]>::try_from(bytes).ok())
        .ok_or_else(|| io::Error::other("peaks file shorter than its header"))
}

pub(crate) fn amplitudes(dat: &[u8]) -> io::Result<Vec<f64>> {
    let version = i32::from_le_bytes(word(dat, 0)?);
    let flags = u32::from_le_bytes(word(dat, 4)?);
    if version != 1 || flags & FLAG_EIGHT_BIT == 0 {
        return Err(io::Error::other(format!(
            "peaks file version {version} flags {flags}, expected an 8-bit version 1"
        )));
    }
    let pairs = usize::try_from(u32::from_le_bytes(word(dat, 16)?)).unwrap_or(usize::MAX);
    let body = dat.get(V1_HEADER_BYTES..).unwrap_or_default();
    Ok(body
        .as_chunks::<2>()
        .0
        .iter()
        .take(pairs)
        .map(|[min, max]| {
            let min = i8::from_le_bytes([*min]);
            let max = i8::from_le_bytes([*max]);
            f64::from(min).abs().max(f64::from(max).abs())
        })
        .collect())
}

// RMS rather than peak per bucket, since mastered audio peaks in every bucket and would pin at full height
#[expect(
    clippy::cast_precision_loss,
    reason = "Pair counts stay far below 2^52"
)]
#[must_use]
pub(crate) fn overview(amplitudes: &[f64]) -> Vec<f64> {
    let length = amplitudes.len();
    let mut levels = Vec::with_capacity(OVERVIEW_BUCKETS);
    for bucket in 0..OVERVIEW_BUCKETS {
        let start = bucket * length / OVERVIEW_BUCKETS;
        let end = ((bucket + 1) * length / OVERVIEW_BUCKETS).max(start + 1);
        let squares: f64 = (start..end)
            .map(|index| amplitudes.get(index).copied().unwrap_or(0.0).powi(2))
            .sum();
        levels.push((squares / (end - start) as f64).sqrt());
    }
    let loudest = levels.iter().copied().fold(0.0, f64::max);
    if loudest == 0.0 {
        return levels;
    }
    levels.iter().map(|level| level / loudest).collect()
}
