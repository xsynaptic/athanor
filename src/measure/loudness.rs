use std::collections::VecDeque;

use ebur128::{EbuR128, Mode};
use serde::{Deserialize, Serialize};

const BINS: usize = 1000;
const LOWEST_LUFS: f64 = -70.0;
const BIN_LU: f64 = 0.1;
const ENERGY_OFFSET: f64 = 0.691;
const GATING_BLOCKS: u64 = 4;
const SHORT_TERM_BLOCKS: usize = 30;

// The crate's histogram layout (0.1 LU bins from −70 LUFS), so merged histograms gate as the crate gates one
#[derive(Clone)]
pub struct Histogram {
    counts: Box<[u64; BINS]>,
}

#[derive(Serialize, Deserialize)]
struct SparseHistogram {
    lowest_lufs: f64,
    bin_lu: f64,
    bins: Vec<(usize, u64)>,
}

impl Serialize for Histogram {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        SparseHistogram {
            lowest_lufs: LOWEST_LUFS,
            bin_lu: BIN_LU,
            bins: self
                .counts
                .iter()
                .enumerate()
                .filter(|(_, count)| **count > 0)
                .map(|(bin, count)| (bin, *count))
                .collect(),
        }
        .serialize(serializer)
    }
}

// Stored histograms come back from etherloom, so a layout other than the crate's is refused rather than rebinned
impl<'de> Deserialize<'de> for Histogram {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let sparse = SparseHistogram::deserialize(deserializer)?;
        let same_layout = sparse.lowest_lufs == LOWEST_LUFS && sparse.bin_lu == BIN_LU;
        if !same_layout {
            return Err(serde::de::Error::custom("histogram layout differs"));
        }
        let mut histogram = Self::default();
        for (bin, count) in sparse.bins {
            let Some(slot) = histogram.counts.get_mut(bin) else {
                return Err(serde::de::Error::custom(format!(
                    "histogram bin {bin} out of range"
                )));
            };
            *slot += count;
        }
        Ok(histogram)
    }
}

impl Default for Histogram {
    fn default() -> Self {
        Self {
            counts: Box::new([0; BINS]),
        }
    }
}

fn to_energy(lufs: f64) -> f64 {
    10_f64.powf((lufs + ENERGY_OFFSET) / 10.0)
}

fn to_lufs(energy: f64) -> f64 {
    10.0 * energy.log10() - ENERGY_OFFSET
}

#[expect(clippy::cast_precision_loss, reason = "Bin indices stay below 1000")]
fn bin_floor(bin: usize) -> f64 {
    to_energy(LOWEST_LUFS + bin as f64 * BIN_LU)
}

#[expect(clippy::cast_precision_loss, reason = "Bin indices stay below 1000")]
fn bin_center(bin: usize) -> f64 {
    to_energy(LOWEST_LUFS + (bin as f64 + 0.5) * BIN_LU)
}

// The highest bin whose floor the energy reaches, as the crate's binary search finds it
#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Clamped to the bin range before the cast"
)]
fn bin_of(energy: f64) -> Option<usize> {
    if energy.is_nan() || energy < bin_floor(0) {
        return None;
    }
    let estimate = ((to_lufs(energy) - LOWEST_LUFS) / BIN_LU).floor();
    let mut bin = estimate.clamp(0.0, 999.0) as usize;
    while bin + 1 < BINS && energy >= bin_floor(bin + 1) {
        bin += 1;
    }
    while bin > 0 && energy < bin_floor(bin) {
        bin -= 1;
    }
    Some(bin)
}

// A threshold inside a bin keeps that bin only when it sits at or below the bin's center
fn gate_start(threshold: f64) -> usize {
    let Some(bin) = bin_of(threshold) else {
        return 0;
    };
    if threshold > bin_center(bin) {
        return bin + 1;
    }
    bin
}

impl Histogram {
    fn add(&mut self, lufs: f64) {
        if let Some(count) = bin_of(to_energy(lufs)).and_then(|bin| self.counts.get_mut(bin)) {
            *count += 1;
        }
    }

    pub fn merge(&mut self, other: &Self) {
        for (count, added) in self.counts.iter_mut().zip(other.counts.iter()) {
            *count += added;
        }
    }

    fn blocks(&self) -> u64 {
        self.counts.iter().sum()
    }

    #[expect(
        clippy::cast_precision_loss,
        reason = "Block counts stay far below 2^52"
    )]
    fn mean_energy(&self, from: usize) -> Option<f64> {
        let mut blocks = 0;
        let mut energy = 0.0;
        for (bin, count) in self.counts.iter().enumerate().skip(from) {
            blocks += count;
            energy += *count as f64 * bin_center(bin);
        }
        if blocks == 0 {
            return None;
        }
        Some(energy / blocks as f64)
    }

    // BS.1770 gating: −70 LUFS absolute (no bin lies below it), then −10 LU relative
    #[must_use]
    pub fn integrated(&self) -> Option<f64> {
        let relative = self.mean_energy(0)? * to_energy(-10.0 - ENERGY_OFFSET);
        self.mean_energy(gate_start(relative)).map(to_lufs)
    }

    // EBU 3342: −20 LU relative gate, then the 10th to 95th percentile of what passes
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        reason = "Percentile ranks of a block count, as the crate computes them"
    )]
    #[must_use]
    pub fn range(&self) -> Option<f64> {
        let relative = self.mean_energy(0)? * to_energy(-20.0 - ENERGY_OFFSET);
        let start = gate_start(relative);
        let below: u64 = self.counts.iter().take(start).sum();
        let gated = self.blocks() - below;
        if gated == 0 {
            return None;
        }
        let rank = |fraction: f64| ((gated - 1) as f64 * fraction + 0.5) as u64 + below;
        let percentile = |rank: u64| {
            let mut cumulative = 0;
            let bin = self
                .counts
                .iter()
                .position(|count| {
                    cumulative += count;
                    cumulative > rank
                })
                .unwrap_or(BINS - 1);
            to_lufs(bin_center(bin))
        };
        Some(percentile(rank(0.95)) - percentile(rank(0.1)))
    }
}

// Histogram mode bounds memory on an 8 h set; the crate keeps its histograms private, so blocks are read back at each boundary
// Short-term blocks for LRA step every 100 ms, as ffmpeg's meter does, where the crate's own step every 1 s
pub struct Meter {
    inner: EbuR128,
    channels: usize,
    block_frames: u64,
    frames: u64,
    gating: Histogram,
    short_term: Histogram,
    recent_blocks: VecDeque<f64>,
}

#[expect(
    clippy::missing_errors_doc,
    reason = "Prototype; step 4 narrows the public surface"
)]
impl Meter {
    pub fn new(channels: usize, rate: u32) -> Result<Self, ebur128::Error> {
        let mode = Mode::I | Mode::S | Mode::SAMPLE_PEAK | Mode::HISTOGRAM;
        let channel_count = u32::try_from(channels).map_err(|_overflow| ebur128::Error::NoMem)?;
        Ok(Self {
            inner: EbuR128::new(channel_count, rate, mode)?,
            channels,
            block_frames: u64::from(rate.saturating_add(5) / 10),
            frames: 0,
            gating: Histogram::default(),
            short_term: Histogram::default(),
            recent_blocks: VecDeque::with_capacity(SHORT_TERM_BLOCKS),
        })
    }

    pub fn add(&mut self, interleaved: &[f64]) -> Result<(), ebur128::Error> {
        let mut rest = interleaved;
        while !rest.is_empty() {
            let to_boundary = self.block_frames - self.frames % self.block_frames;
            let frames = usize::try_from(to_boundary)
                .unwrap_or(usize::MAX)
                .min(rest.len() / self.channels.max(1));
            if frames == 0 {
                return Ok(());
            }
            let (now, later) = rest.split_at(frames * self.channels);
            self.inner.add_frames_f64(now)?;
            self.frames += frames as u64;
            rest = later;
            if self.frames.is_multiple_of(self.block_frames) {
                self.close_block()?;
            }
        }
        Ok(())
    }

    fn close_block(&mut self) -> Result<(), ebur128::Error> {
        let blocks = self.frames / self.block_frames;
        if blocks >= GATING_BLOCKS {
            self.gating.add(self.inner.loudness_momentary()?);
        }
        if self.recent_blocks.len() == SHORT_TERM_BLOCKS {
            self.recent_blocks.pop_front();
        }
        self.recent_blocks
            .push_back(to_energy(self.inner.loudness_window(100)?));
        if self.recent_blocks.len() == SHORT_TERM_BLOCKS {
            #[expect(clippy::cast_precision_loss, reason = "Thirty blocks")]
            let mean = self.recent_blocks.iter().sum::<f64>() / SHORT_TERM_BLOCKS as f64;
            self.short_term.add(to_lufs(mean));
        }
        Ok(())
    }

    pub fn momentary(&self) -> Result<f64, ebur128::Error> {
        self.inner.loudness_momentary()
    }

    pub fn short_term(&self) -> Result<f64, ebur128::Error> {
        self.inner.loudness_shortterm()
    }

    #[must_use]
    pub fn crate_integrated(&self) -> Option<f64> {
        self.inner
            .loudness_global()
            .ok()
            .filter(|lufs| lufs.is_finite())
    }

    #[must_use]
    pub fn finish(&self, true_peak_dbtp: Reading, true_peak_analyzer: String) -> Loudness {
        let channels = u32::try_from(self.channels).unwrap_or(0);
        let peak = |read: &dyn Fn(u32) -> Result<f64, ebur128::Error>| {
            let linear = (0..channels)
                .filter_map(|channel| read(channel).ok())
                .fold(0.0_f64, f64::max);
            (linear > 0.0).then(|| 20.0 * linear.log10())
        };
        let seconds = |blocks: u64| self.frames >= blocks * self.block_frames;
        let integrated = if seconds(GATING_BLOCKS) {
            self.gating.integrated().map_or(
                Reading::Absent("no block above the absolute gate"),
                Reading::Value,
            )
        } else {
            Reading::Absent("shorter than 0.4 s")
        };
        let range = if seconds(SHORT_TERM_BLOCKS as u64) {
            self.short_term.range().map_or(
                Reading::Absent("no block above the absolute gate"),
                Reading::Value,
            )
        } else {
            Reading::Absent("shorter than 3 s")
        };
        Loudness {
            analyzer: "ebur128 0.1.11",
            integrated_lufs: integrated,
            range_lu: range,
            sample_peak_dbfs: peak(&|channel| self.inner.sample_peak(channel))
                .map_or(Reading::Absent("digital silence"), Reading::Value),
            true_peak_dbtp,
            true_peak_analyzer,
            gating_histogram: self.gating.clone(),
            short_term_histogram: self.short_term.clone(),
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Serialize)]
#[serde(untagged)]
pub enum Reading {
    Value(f64),
    Absent(&'static str),
}

impl Reading {
    #[must_use]
    pub fn value(self) -> Option<f64> {
        match self {
            Self::Value(value) => Some(value),
            Self::Absent(_) => None,
        }
    }
}

#[derive(Serialize)]
pub struct Loudness {
    pub analyzer: &'static str,
    pub integrated_lufs: Reading,
    pub range_lu: Reading,
    pub sample_peak_dbfs: Reading,
    pub true_peak_dbtp: Reading,
    // The crate's BS.1770 reference interpolator under-read seed masters by up to 0.87 dB, so ffmpeg's soxr oversamples instead
    pub true_peak_analyzer: String,
    pub gating_histogram: Histogram,
    pub short_term_histogram: Histogram,
}
