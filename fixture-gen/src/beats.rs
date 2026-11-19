use std::f64::consts::TAU;

use crate::signal::{Signal, seconds_to_frames};

const SECONDS: f64 = 180.0;

// Curator BPMs are whole numbers, so these measure resolution off the integer grid and whether drift shows
#[derive(Clone, Debug)]
pub struct BeatPattern {
    pub name: String,
    pub start_bpm: f64,
    pub end_bpm: f64,
}

#[must_use]
pub fn beat_patterns() -> Vec<BeatPattern> {
    let steady = [
        72.6, 87.5, 112.33, 123.4, 128.0, 133.333, 138.25, 145.7, 152.125,
    ];
    let mut patterns: Vec<BeatPattern> = steady
        .iter()
        .map(|bpm| BeatPattern {
            name: format!("beats-{bpm:.3}"),
            start_bpm: *bpm,
            end_bpm: *bpm,
        })
        .collect();
    patterns.push(BeatPattern {
        name: "beats-drift-140.000-141.500".into(),
        start_bpm: 140.0,
        end_bpm: 141.5,
    });
    patterns
}

impl BeatPattern {
    #[must_use]
    pub fn mean_bpm(&self) -> f64 {
        f64::midpoint(self.start_bpm, self.end_bpm)
    }

    // Kick on the beat, a rolling bass on the other three sixteenths, a hat on the offbeat
    #[must_use]
    pub fn signal(&self, sample_rate: u32) -> Signal {
        let frames = seconds_to_frames(sample_rate, SECONDS);
        let rate = f64::from(sample_rate);
        let slope = (self.end_bpm - self.start_bpm) / SECONDS;
        let mut noise = 0x9E37_79B9_7F4A_7C15_u64;
        let mut previous_noise = 0.0;
        Signal::from_fn(sample_rate, 1, frames, |frame, _| {
            #[expect(
                clippy::cast_precision_loss,
                reason = "Frame indices stay far below 2^52"
            )]
            let time = frame as f64 / rate;
            let bpm = self.start_bpm + slope * time;
            let beats = (self.start_bpm * time + slope * time * time / 2.0) / 60.0;
            let sixteenths = beats * 4.0;
            let step = sixteenths.floor();
            let since = (sixteenths - step) * 15.0 / bpm;

            noise ^= noise << 13;
            noise ^= noise >> 7;
            noise ^= noise << 17;
            #[expect(
                clippy::cast_precision_loss,
                reason = "Only the noise's shape matters, not every bit"
            )]
            let white = (noise >> 11) as f64 / (1_u64 << 53) as f64 * 2.0 - 1.0;
            let bright = white - previous_noise;
            previous_noise = white;

            #[expect(
                clippy::cast_possible_truncation,
                reason = "The step count is a whole number well inside i64"
            )]
            let position = (step as i64).rem_euclid(4);
            match position {
                0 => {
                    let phase = TAU * (50.0 * since + 3.0 * (1.0 - (-since / 0.03).exp()));
                    0.5 * (-since / 0.25).exp() * phase.sin()
                }
                2 => {
                    0.3 * (-since / 0.08).exp() * (TAU * 55.0 * since).sin()
                        + 0.15 * (-since / 0.02).exp() * bright
                }
                _ => 0.3 * (-since / 0.08).exp() * (TAU * 55.0 * since).sin(),
            }
        })
    }
}
