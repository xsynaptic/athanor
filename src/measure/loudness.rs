use std::collections::VecDeque;

use ebur128::{EbuR128, Mode};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

const BINS: usize = 1000;
const LOWEST_LUFS: f64 = -70.0;
const BIN_LU: f64 = 0.1;
const ENERGY_OFFSET: f64 = 0.691;
const GATING_BLOCKS: u64 = 4;
const SHORT_TERM_BLOCKS: usize = 30;

// The crate's layout, so merged histograms gate as the crate gates one
#[derive(Clone)]
pub(crate) struct Histogram {
    counts: Box<[u64; BINS]>,
}

#[derive(Serialize, Deserialize, JsonSchema)]
#[schemars(rename = "Histogram")]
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

    pub(crate) fn merge(&mut self, other: &Self) {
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

    // The absolute −70 LUFS gate is the histogram's floor, so only the relative gate runs
    #[must_use]
    pub(crate) fn integrated(&self) -> Option<f64> {
        let relative = self.mean_energy(0)? * to_energy(-10.0 - ENERGY_OFFSET);
        self.mean_energy(gate_start(relative)).map(to_lufs)
    }

    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_precision_loss,
        clippy::cast_sign_loss,
        reason = "Percentile ranks of a block count, as the crate computes them"
    )]
    #[must_use]
    pub(crate) fn range(&self) -> Option<f64> {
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

impl Meter {
    /// # Errors
    /// When ebur128 cannot take the channel count or rate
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

    /// # Errors
    /// When ebur128 rejects the frames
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

    /// # Errors
    /// When ebur128 cannot read its window
    pub fn momentary(&self) -> Result<f64, ebur128::Error> {
        self.inner.loudness_momentary()
    }

    /// # Errors
    /// When ebur128 cannot read its window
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
    pub fn integrated(&self) -> Reading {
        if self.frames < GATING_BLOCKS * self.block_frames {
            return Reading::absent(Absence::ShorterThanGatingBlock);
        }
        Reading::from_value(self.gating.integrated(), Absence::BelowAbsoluteGate)
    }

    #[must_use]
    pub fn range(&self) -> Reading {
        if self.frames < SHORT_TERM_BLOCKS as u64 * self.block_frames {
            return Reading::absent(Absence::ShorterThanShortTermBlock);
        }
        Reading::from_value(self.short_term.range(), Absence::BelowAbsoluteGate)
    }

    #[must_use]
    pub fn sample_peak(&self) -> Reading {
        let channels = u32::try_from(self.channels).unwrap_or(0);
        let linear = (0..channels)
            .filter_map(|channel| self.inner.sample_peak(channel).ok())
            .fold(0.0_f64, f64::max);
        if linear > 0.0 {
            return Reading::Value {
                value: 20.0 * linear.log10(),
            };
        }
        Reading::absent(Absence::DigitalSilence)
    }

    #[must_use]
    pub fn finish(&self, true_peak_dbtp: Reading, true_peak_analyzer: String) -> Loudness {
        Loudness {
            analyzer: "ebur128 0.1.11",
            integrated_lufs: self.integrated(),
            range_lu: self.range(),
            sample_peak_dbfs: self.sample_peak(),
            true_peak_dbtp,
            true_peak_analyzer,
            gating_histogram: self.gating.clone(),
            short_term_histogram: self.short_term.clone(),
        }
    }
}

// Tagged, so a reading that is absent says why rather than reading as a number or `null`
#[derive(Clone, Copy, Debug, PartialEq, Serialize, Deserialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub enum Reading {
    Value { value: f64 },
    Absent { reason: Absence },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub enum Absence {
    DigitalSilence,
    BelowAbsoluteGate,
    // Under 0.4 s
    ShorterThanGatingBlock,
    // Under 3 s
    ShorterThanShortTermBlock,
}

impl Reading {
    #[must_use]
    pub fn absent(reason: Absence) -> Self {
        Self::Absent { reason }
    }

    #[must_use]
    pub fn from_value(value: Option<f64>, otherwise: Absence) -> Self {
        value.map_or(Self::absent(otherwise), |value| Self::Value { value })
    }

    #[must_use]
    pub fn value(self) -> Option<f64> {
        match self {
            Self::Value { value } => Some(value),
            Self::Absent { .. } => None,
        }
    }
}

#[derive(Serialize, JsonSchema)]
pub struct Loudness {
    pub(crate) analyzer: &'static str,
    pub integrated_lufs: Reading,
    pub range_lu: Reading,
    pub sample_peak_dbfs: Reading,
    pub true_peak_dbtp: Reading,
    pub(crate) true_peak_analyzer: String,
    #[schemars(with = "SparseHistogram")]
    pub(crate) gating_histogram: Histogram,
    #[schemars(with = "SparseHistogram")]
    pub(crate) short_term_histogram: Histogram,
}
