use std::io::{self, BufReader, Read};

// etherloom's bandsParams, so the player reads one format from either generator
pub(crate) const BAND_COUNT: usize = 3;
pub(crate) const EDGES_HZ: [u32; 2] = [200, 2000];
pub(crate) const SAMPLES_PER_FRAME: u32 = 1024;
const FORMAT_VERSION: i32 = 1;
const DECIBEL_RANGE: u32 = 60;
const VALUE_KIND_RMS_DB: u32 = 1;
const FILTER_ORDER: &str = "4th";

// An explicit average, since ffmpeg's default stereo downmix reads 1.41 times louder than the peaks
#[must_use]
pub(crate) fn filter(input: &str, channels: usize) -> String {
    let share = if channels == 1 { "1" } else { "0.5" };
    let mix = (0..channels)
        .map(|channel| format!("{share}*c{channel}"))
        .collect::<Vec<_>>()
        .join("+");
    let [low, high] = EDGES_HZ;
    format!(
        "[{input}]pan=mono|c0={mix},acrossover=split={low} {high}:order={FILTER_ORDER}[low][mid][high];[low][mid][high]amerge=inputs={BAND_COUNT}[bands]"
    )
}

// The player draws an all-zero frame untinted, so 0 is kept for digital silence alone
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Clamped to 1..=255 before the cast"
)]
fn level(mean_square: f64) -> u8 {
    if mean_square == 0.0 {
        return 0;
    }
    let decibels = 10.0 * mean_square.log10();
    let level = (255.0 * (1.0 + decibels / f64::from(DECIBEL_RANGE))).round();
    level.clamp(1.0, 255.0) as u8
}

// Streams the f32 sample sets, since a long set's floats run to gigabytes
pub(crate) fn reduce(stdout: &mut dyn Read) -> io::Result<Vec<u8>> {
    let mut reader = BufReader::with_capacity(1 << 20, stdout);
    let mut levels = Vec::new();
    let mut squares = [0.0_f64; BAND_COUNT];
    let mut in_frame = 0_u32;
    let mut set = [0_u8; 4 * BAND_COUNT];
    loop {
        match reader.read_exact(&mut set) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error),
        }
        for (sum, bytes) in squares.iter_mut().zip(set.as_chunks::<4>().0) {
            let value = f64::from(f32::from_le_bytes(*bytes));
            *sum += value * value;
        }
        in_frame += 1;
        if in_frame == SAMPLES_PER_FRAME {
            close(&mut levels, &mut squares, &mut in_frame);
        }
    }
    if in_frame > 0 {
        close(&mut levels, &mut squares, &mut in_frame);
    }
    Ok(levels)
}

fn close(levels: &mut Vec<u8>, squares: &mut [f64; BAND_COUNT], in_frame: &mut u32) {
    for sum in squares.iter_mut() {
        levels.push(level(*sum / f64::from(*in_frame)));
        *sum = 0.0;
    }
    *in_frame = 0;
}

#[must_use]
pub(crate) fn file(levels: &[u8], sample_rate: u32) -> Vec<u8> {
    let frames = u32::try_from(levels.len() / BAND_COUNT).unwrap_or(u32::MAX);
    let mut bytes = Vec::with_capacity(36 + levels.len());
    bytes.extend_from_slice(&FORMAT_VERSION.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&SAMPLES_PER_FRAME.to_le_bytes());
    bytes.extend_from_slice(&frames.to_le_bytes());
    bytes.extend_from_slice(&u32::try_from(BAND_COUNT).unwrap_or(0).to_le_bytes());
    for edge in EDGES_HZ {
        bytes.extend_from_slice(&edge.to_le_bytes());
    }
    bytes.extend_from_slice(&VALUE_KIND_RMS_DB.to_le_bytes());
    bytes.extend_from_slice(&DECIBEL_RANGE.to_le_bytes());
    bytes.extend_from_slice(levels);
    bytes
}
