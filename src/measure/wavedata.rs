// Plazmoid's waveform format, version 2, in overall mode with bands; `FORMAT.md` in `@xsynaptic/plazmoid-wavedata` is the spec
use std::io::{self, BufReader, Read};

use schemars::JsonSchema;
use serde::Serialize;

use crate::policy::{WaveformMode, WaveformPolicy};

pub(crate) const FILE: &str = "waveform.wavedata";
const MAGIC: &[u8; 4] = b"PZWD";
const HEADER_BYTES: u16 = 32;
const SAMPLES_PER_PAIR: u16 = 256;
const PAIRS_PER_RECORD: u8 = 4;
const PAIR_BYTES: usize = 3;
const BAND_COUNT: usize = 3;
const RECORD_BYTES: u8 = 15;
const SAMPLES_PER_RECORD: u32 = 1024;
const FIELD_BANDS: u8 = 1;
const DECIBEL_RANGE: u8 = 60;
const STEREO: usize = 2;
// Low, mid and high, each as left then right, as `amerge` lays out three stereo inputs
pub(crate) const BAND_CHANNELS: usize = BAND_COUNT * STEREO;
const OVERVIEW_BUCKETS: u32 = 400;
const FULL_SCALE_SQUARED: f64 = 1_073_741_824.0;
const QUIET_SHARE: f64 = 0.1;
const LOUD_SHARE: f64 = 0.95;
const MEDIAN_SHARE: f64 = 0.5;
// Level 1 is the floor, which the range leaves out
const LOWEST_RANGE_LEVEL: usize = 2;

#[derive(Serialize, JsonSchema, Debug, PartialEq, Eq)]
pub(crate) struct Facts {
    pub(crate) format_version: u16,
    pub(crate) sample_rate: u32,
    pub(crate) pair_count: u32,
    pub(crate) mode: WaveformMode,
    pub(crate) rms_range: [u8; 2],
    pub(crate) bands: BandFacts,
    pub(crate) overview: String,
}

#[derive(Serialize, JsonSchema, Debug, PartialEq, Eq)]
#[schemars(rename = "WaveformBands")]
pub(crate) struct BandFacts {
    pub(crate) medians: [u8; BAND_COUNT],
}

// ffmpeg's `acrossover` is the spec's reference, so only the bands leave the tool's own arithmetic
#[must_use]
pub(crate) fn filter(input: &str, policy: &WaveformPolicy) -> String {
    let [low, high] = policy.band_edges_hz;
    let order = policy.crossover_order;
    format!(
        "[{input}]aformat=sample_fmts=fltp:channel_layouts=stereo,acrossover=split={low} {high}:order={order}[low][mid][high];[low][mid][high]amerge=inputs={BAND_COUNT}[bands]"
    )
}

// The pairs come from the base's samples in integers, so no float rounding moves one
#[derive(Default)]
pub(crate) struct Pairs {
    bytes: Vec<u8>,
    // Kept per pair, so the overview reduces from the samples rather than from rounded bytes
    squares: Vec<u64>,
    frames: u64,
    low: i16,
    high: i16,
    sum: u64,
}

impl Pairs {
    pub(crate) fn add(&mut self, left: i16, right: i16) {
        if self.frames.is_multiple_of(u64::from(SAMPLES_PER_PAIR)) {
            self.low = left.min(right);
            self.high = left.max(right);
        } else {
            self.low = self.low.min(left).min(right);
            self.high = self.high.max(left).max(right);
        }
        self.sum += square(left) + square(right);
        self.frames += 1;
        if self.frames.is_multiple_of(u64::from(SAMPLES_PER_PAIR)) {
            self.close(SAMPLES_PER_PAIR);
        }
    }

    fn close(&mut self, frames: u16) {
        self.bytes.push(peak_byte(self.low));
        self.bytes.push(peak_byte(self.high));
        #[expect(
            clippy::cast_precision_loss,
            reason = "A pair's sum of squares stays under 2^40"
        )]
        let sum = self.sum as f64;
        self.bytes
            .push(level(sum / (f64::from(frames) * 2.0 * FULL_SCALE_SQUARED)));
        self.squares.push(self.sum);
        self.sum = 0;
    }

    fn finish(&mut self) {
        let partial = self.frames % u64::from(SAMPLES_PER_PAIR);
        if let Ok(frames @ 1..) = u16::try_from(partial) {
            self.close(frames);
        }
    }
}

fn square(sample: i16) -> u64 {
    u64::from(sample.unsigned_abs()).pow(2)
}

// Truncated toward zero, as the spec and audiowaveform divide
fn peak_byte(sample: i16) -> u8 {
    let reduced = i8::try_from(sample / 256).unwrap_or_default();
    let [byte] = reduced.to_le_bytes();
    byte
}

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

pub(crate) struct BandLevels {
    levels: Vec<u8>,
    frames: u64,
}

// Streams the f32 sets, since a long base's floats run to gigabytes
pub(crate) fn reduce_bands(stdout: &mut dyn Read) -> io::Result<BandLevels> {
    let mut reader = BufReader::with_capacity(1 << 20, stdout);
    let mut levels = Vec::new();
    let mut squares = [0.0_f64; BAND_COUNT];
    let mut in_record = 0_u32;
    let mut frames = 0_u64;
    let mut set = [0_u8; 4 * BAND_CHANNELS];
    loop {
        match reader.read_exact(&mut set) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(error) => return Err(error),
        }
        for (channel, bytes) in set.as_chunks::<4>().0.iter().enumerate() {
            let value = f64::from(f32::from_le_bytes(*bytes));
            if let Some(sum) = squares.get_mut(channel / STEREO) {
                *sum += value * value;
            }
        }
        in_record += 1;
        frames += 1;
        if in_record == SAMPLES_PER_RECORD {
            close_record(&mut levels, &mut squares, in_record);
            in_record = 0;
        }
    }
    if in_record > 0 {
        close_record(&mut levels, &mut squares, in_record);
    }
    Ok(BandLevels { levels, frames })
}

fn close_record(levels: &mut Vec<u8>, squares: &mut [f64; BAND_COUNT], frames: u32) {
    for sum in squares.iter_mut() {
        levels.push(level(*sum / (f64::from(frames) * 2.0)));
        *sum = 0.0;
    }
}

pub(crate) fn write(
    mut pairs: Pairs,
    bands: &BandLevels,
    sample_rate: u32,
    policy: &WaveformPolicy,
) -> io::Result<(Vec<u8>, Facts)> {
    pairs.finish();
    if pairs.frames != bands.frames {
        return Err(io::Error::other(format!(
            "waveform bands cover {} frames, the pairs {}",
            bands.frames, pairs.frames
        )));
    }
    let (Ok(sample_count @ 1..), Ok(pair_count)) = (
        u32::try_from(pairs.frames),
        u32::try_from(pairs.squares.len()),
    ) else {
        return Err(io::Error::other(format!(
            "waveform of {} frames does not fit the header",
            pairs.frames
        )));
    };
    let record_pair_bytes = usize::from(PAIRS_PER_RECORD) * PAIR_BYTES;
    let records = pairs.bytes.len().div_ceil(record_pair_bytes);
    if bands.levels.len() != records * BAND_COUNT {
        return Err(io::Error::other(
            "waveform bands and pairs disagree on records",
        ));
    }
    let mut file = header(policy, sample_rate, pair_count, sample_count);
    let mut slots = pairs.bytes.chunks(record_pair_bytes);
    for record_levels in bands.levels.chunks(BAND_COUNT) {
        let record_pairs = slots.next().unwrap_or_default();
        file.extend_from_slice(record_pairs);
        file.resize(file.len() + record_pair_bytes - record_pairs.len(), 0);
        file.extend_from_slice(record_levels);
    }
    let rms_counts = counts(pairs.bytes.iter().skip(PAIR_BYTES - 1).step_by(PAIR_BYTES));
    let medians = [0, 1, 2].map(|band| {
        let band_counts = counts(bands.levels.iter().skip(band).step_by(BAND_COUNT));
        level_at_share(&band_counts, MEDIAN_SHARE, 1)
    });
    let facts = Facts {
        format_version: policy.format_version,
        sample_rate,
        pair_count,
        mode: policy.mode,
        rms_range: [
            level_at_share(&rms_counts, QUIET_SHARE, LOWEST_RANGE_LEVEL),
            level_at_share(&rms_counts, LOUD_SHARE, LOWEST_RANGE_LEVEL),
        ],
        bands: BandFacts { medians },
        overview: base64(&overview(&pairs.squares, pairs.frames)),
    };
    Ok((file, facts))
}

fn header(
    policy: &WaveformPolicy,
    sample_rate: u32,
    pair_count: u32,
    sample_count: u32,
) -> Vec<u8> {
    let mut bytes = Vec::with_capacity(usize::from(HEADER_BYTES));
    let [first_edge, second_edge] = policy.band_edges_hz;
    bytes.extend_from_slice(MAGIC);
    bytes.extend_from_slice(&policy.format_version.to_le_bytes());
    bytes.extend_from_slice(&HEADER_BYTES.to_le_bytes());
    bytes.extend_from_slice(&sample_rate.to_le_bytes());
    bytes.extend_from_slice(&pair_count.to_le_bytes());
    bytes.extend_from_slice(&SAMPLES_PER_PAIR.to_le_bytes());
    bytes.extend_from_slice(&[
        PAIRS_PER_RECORD,
        RECORD_BYTES,
        policy.mode.code(),
        FIELD_BANDS,
        DECIBEL_RANGE,
        0,
    ]);
    bytes.extend_from_slice(&first_edge.to_le_bytes());
    bytes.extend_from_slice(&second_edge.to_le_bytes());
    bytes.extend_from_slice(&sample_count.to_le_bytes());
    bytes
}

fn counts<'level>(levels: impl Iterator<Item = &'level u8>) -> [u64; 256] {
    let mut counts = [0_u64; 256];
    for level in levels {
        if let Some(count) = counts.get_mut(usize::from(*level)) {
            *count += 1;
        }
    }
    counts
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Counts stay far below 2^52, and the rank is a positive whole number"
)]
fn level_at_share(counts: &[u64; 256], share: f64, lowest: usize) -> u8 {
    let considered = counts.get(lowest..).unwrap_or_default();
    let total: u64 = considered.iter().sum();
    if total == 0 {
        return 0;
    }
    let rank = ((share * total as f64).ceil() as u64).max(1);
    let mut seen = 0;
    for (offset, count) in considered.iter().enumerate() {
        seen += count;
        if seen >= rank {
            return u8::try_from(lowest + offset).unwrap_or(u8::MAX);
        }
    }
    0
}

// Summed in f64 in pair order, as the reference writer does, so a long bucket rounds as its does
#[expect(
    clippy::cast_precision_loss,
    reason = "Each pair's sum of squares is exact in f64"
)]
fn overview(squares: &[u64], frames: u64) -> Vec<u8> {
    let pair_count = squares.len() as u64;
    let buckets = pair_count.min(u64::from(OVERVIEW_BUCKETS));
    let pair_frames = u64::from(SAMPLES_PER_PAIR);
    (0..buckets)
        .map(|bucket| {
            let start = bucket * pair_count / buckets;
            let end = ((bucket + 1) * pair_count / buckets).max(start + 1);
            let in_bucket = (end * pair_frames).min(frames) - start * pair_frames;
            let sum: f64 = squares
                .iter()
                .take(usize::try_from(end).unwrap_or(usize::MAX))
                .skip(usize::try_from(start).unwrap_or(usize::MAX))
                .map(|square| *square as f64)
                .sum();
            level(sum / (in_bucket as f64 * 2.0 * FULL_SCALE_SQUARED))
        })
        .collect()
}

const BASE64: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

fn base64(bytes: &[u8]) -> String {
    let mut text = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for group in bytes.chunks(3) {
        let [first, second, third] =
            [0, 1, 2].map(|index| u32::from(group.get(index).copied().unwrap_or(0)));
        let joined = (first << 16) | (second << 8) | third;
        for index in 0..4 {
            if index > group.len() {
                text.push('=');
                continue;
            }
            let sextet = (joined >> (18 - 6 * index)) & 0x3f;
            let symbol = usize::try_from(sextet)
                .ok()
                .and_then(|sextet| BASE64.get(sextet).copied())
                .unwrap_or(b'=');
            text.push(char::from(symbol));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use std::fs;
    use std::path::PathBuf;

    use serde_json::Value;

    use super::*;
    use crate::policy::DEFAULT;

    fn vendored(name: &str) -> Vec<u8> {
        fs::read(
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("tests/wavedata")
                .join(name),
        )
        .unwrap()
    }

    fn runs(value: &Value) -> impl Iterator<Item = &Value> {
        value.as_array().unwrap().iter().flat_map(|run| {
            std::iter::repeat_n(
                run,
                usize::try_from(run["frames"].as_u64().unwrap()).unwrap(),
            )
        })
    }

    fn sample(value: &Value) -> i16 {
        i16::try_from(value.as_i64().unwrap()).unwrap()
    }

    // Hands the bands over a few bytes at a time, so a read ends inside a frame
    struct Trickle(Vec<u8>, usize);

    impl Read for Trickle {
        fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
            let rest = &self.0[self.1..];
            let length = rest.len().min(buffer.len()).min(7);
            buffer[..length].copy_from_slice(&rest[..length]);
            self.1 += length;
            Ok(length)
        }
    }

    #[test]
    fn the_golden_input_writes_plazmoid_s_overall_file_and_facts() {
        let golden: Value = serde_json::from_slice(&vendored("golden.json")).unwrap();
        let mut pairs = Pairs::default();
        for run in runs(&golden["stereo"]) {
            pairs.add(sample(&run["left"]), sample(&run["right"]));
        }
        #[expect(
            clippy::cast_possible_truncation,
            reason = "The fixture's values are f32"
        )]
        let floats: Vec<u8> = runs(&golden["bands"]["overall"])
            .flat_map(|run| ["low", "mid", "high"].map(|band| &run[band]))
            .flat_map(|channels| channels.as_array().unwrap())
            .flat_map(|value| (value.as_f64().unwrap() as f32).to_le_bytes())
            .collect();
        let bands = reduce_bands(&mut Trickle(floats, 0)).unwrap();
        let rate = u32::try_from(golden["sampleRate"].as_u64().unwrap()).unwrap();
        let (file, facts) = write(pairs, &bands, rate, &DEFAULT.waveform).unwrap();
        assert_eq!(file, vendored("overall.wavedata"));

        let expected = &golden["overall"]["facts"];
        let facts = serde_json::to_value(&facts).unwrap();
        for (ours, theirs) in [
            ("format_version", "formatVersion"),
            ("sample_rate", "sampleRate"),
            ("pair_count", "pairCount"),
            ("mode", "mode"),
            ("rms_range", "rmsRange"),
            ("bands", "bands"),
            ("overview", "overview"),
        ] {
            assert_eq!(facts[ours], expected[theirs], "{ours}");
        }
    }
}
