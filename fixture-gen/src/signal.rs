use std::f64::consts::TAU;

use crate::Error;
use crate::pcm::{Pcm, Samples};

// Interleaved samples in full-scale units, before quantizing to a stored format
#[derive(Clone, Debug)]
pub struct Signal {
    pub sample_rate: u32,
    pub channels: u16,
    pub values: Vec<f64>,
}

#[must_use]
pub fn amplitude(dbfs: f64) -> f64 {
    10_f64.powf(dbfs / 20.0)
}

#[must_use]
pub fn seconds_to_frames(sample_rate: u32, seconds: f64) -> usize {
    let frames = (f64::from(sample_rate) * seconds).round();
    float_to_usize(frames)
}

impl Signal {
    pub fn from_fn(
        sample_rate: u32,
        channels: u16,
        frames: usize,
        mut sample: impl FnMut(usize, u16) -> f64,
    ) -> Self {
        let mut values = Vec::with_capacity(frames * usize::from(channels));
        for frame in 0..frames {
            for channel in 0..channels {
                values.push(sample(frame, channel));
            }
        }
        Self {
            sample_rate,
            channels,
            values,
        }
    }

    // One frequency per channel, so a swapped or dropped channel shows in a comparison
    #[must_use]
    pub fn sine(sample_rate: u32, frames: usize, frequencies: &[f64], peak_dbfs: f64) -> Self {
        let peak = amplitude(peak_dbfs);
        let channels = channel_count(frequencies.len());
        Self::from_fn(sample_rate, channels, frames, |frame, channel| {
            let frequency = frequencies
                .get(usize::from(channel))
                .copied()
                .unwrap_or(0.0);
            peak * phase_at(sample_rate, frame, frequency).sin()
        })
    }

    #[must_use]
    pub fn silence(sample_rate: u32, channels: u16, frames: usize) -> Self {
        Self::from_fn(sample_rate, channels, frames, |_, _| 0.0)
    }

    // Every half period is a run pinned at full scale, the shape clipping detection counts
    #[must_use]
    pub fn clipped_square(sample_rate: u32, channels: u16, frames: usize, frequency: f64) -> Self {
        Self::from_fn(sample_rate, channels, frames, |frame, _| {
            if phase_at(sample_rate, frame, frequency).sin() >= 0.0 {
                1.0
            } else {
                -1.0
            }
        })
    }

    #[must_use]
    pub fn dc_offset(sample_rate: u32, channels: u16, frames: usize, offset: f64) -> Self {
        let peak = amplitude(-20.0);
        Self::from_fn(sample_rate, channels, frames, |frame, _| {
            offset + peak * phase_at(sample_rate, frame, 997.0).sin()
        })
    }

    #[must_use]
    pub fn frames(&self) -> usize {
        self.values.len() / usize::from(self.channels)
    }

    pub fn concat(segments: &[Self]) -> Result<Self, Error> {
        let Some(first) = segments.first() else {
            return Err("no segments to join".into());
        };
        let mut joined = Self {
            sample_rate: first.sample_rate,
            channels: first.channels,
            values: Vec::new(),
        };
        for segment in segments {
            if segment.sample_rate != joined.sample_rate || segment.channels != joined.channels {
                return Err("segments differ in rate or channel count".into());
            }
            joined.values.extend(&segment.values);
        }
        Ok(joined)
    }

    // Rounds to nearest and saturates, so +1.0 lands on the largest positive code
    pub fn quantize(&self, bits: u16) -> Result<Pcm, Error> {
        if !(2..=32).contains(&bits) {
            return Err(format!("cannot quantize to {bits} bits").into());
        }
        let scale = f64::from(1_u32 << (bits - 1));
        let values = self
            .values
            .iter()
            .map(|value| saturate(value * scale, bits))
            .collect();
        Ok(self.pcm(Samples::Int { bits, values }))
    }

    #[must_use]
    pub fn to_f32(&self) -> Pcm {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "Narrowing to f32 is the conversion a 32-bit float file stores"
        )]
        let values = self.values.iter().map(|value| *value as f32).collect();
        self.pcm(Samples::F32(values))
    }

    #[must_use]
    pub fn to_f64(&self) -> Pcm {
        self.pcm(Samples::F64(self.values.clone()))
    }

    fn pcm(&self, samples: Samples) -> Pcm {
        Pcm {
            sample_rate: self.sample_rate,
            channels: self.channels,
            samples,
        }
    }
}

fn phase_at(sample_rate: u32, frame: usize, frequency: f64) -> f64 {
    TAU * frequency * usize_to_float(frame) / f64::from(sample_rate)
}

fn channel_count(count: usize) -> u16 {
    u16::try_from(count).unwrap_or(u16::MAX)
}

#[expect(
    clippy::cast_possible_truncation,
    reason = "The value is clamped to the integer range first"
)]
fn saturate(value: f64, bits: u16) -> i32 {
    let max = f64::from(1_u32 << (bits - 1)) - 1.0;
    let min = -max - 1.0;
    value.round().clamp(min, max) as i32
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Frame counts are non-negative and far below 2^52"
)]
fn float_to_usize(value: f64) -> usize {
    value.max(0.0) as usize
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Frame indices stay far below 2^52, where f64 is exact"
)]
fn usize_to_float(value: usize) -> f64 {
    value as f64
}
