//! EBU Tech 3341 and 3342 (2023) minimum-requirements signals, rebuilt from the documents; the EBU's own files may not be redistributed
//! Left out: 3341 case 6 (5.0 channels, which the tool refuses) and cases 11 and 14 (live-meter variants of 10 and 13)
//! Left out: 3341 cases 7 and 8 and 3342 cases 5 and 6 (authentic programme, EBU files only)

use std::f64::consts::{PI, TAU};

use crate::Error;
use crate::signal::{Signal, amplitude, seconds_to_frames};

pub const LOUDNESS_TOLERANCE_LU: f64 = 0.1;
pub const TRUE_PEAK_ABOVE_DB: f64 = 0.2;
pub const TRUE_PEAK_BELOW_DB: f64 = 0.4;
pub const LOUDNESS_RANGE_TOLERANCE_LU: f64 = 1.0;

const TONE_HZ: f64 = 1000.0;
const CHANNELS: u16 = 2;
const TRUE_PEAK_SECONDS: f64 = 2.0;
const FADE_SECONDS: f64 = 0.01;
const OVERSAMPLING: usize = 4;
const LOWPASS_TAPS: usize = 257;

pub struct Case {
    pub id: String,
    pub expected: Expected,
    recipe: Recipe,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Expected {
    Loudness { measure: Measure, lufs: f64 },
    TruePeak { dbtp: f64 },
    LoudnessRange { lu: f64 },
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Measure {
    // Momentary, short-term and integrated all read the value
    Steady,
    Integrated,
    ShortTermAfter { seconds: f64 },
    MomentaryAfter { seconds: f64 },
    MaxShortTerm,
    MaxMomentary,
}

enum Recipe {
    // `None` is silence; phase runs on across segments
    Tones(Vec<(f64, Option<f64>)>),
    Sine {
        divisor: u32,
        peak: f64,
        phase_degrees: f64,
    },
    // 3341 cases 20 to 23
    Burst {
        offset: usize,
    },
}

impl Case {
    pub fn signal(&self, sample_rate: u32) -> Result<Signal, Error> {
        match &self.recipe {
            Recipe::Tones(segments) => Ok(tones(sample_rate, segments)),
            Recipe::Sine {
                divisor,
                peak,
                phase_degrees,
            } => Ok(tapered_sine(sample_rate, *divisor, *peak, *phase_degrees)),
            Recipe::Burst { offset } => burst(sample_rate, *offset),
        }
    }
}

#[must_use]
pub fn tech_3341() -> Vec<Case> {
    let loudness = |measure, lufs| Expected::Loudness { measure, lufs };
    let mut cases = vec![
        case(
            "3341-01",
            loudness(Measure::Steady, -23.0),
            Recipe::Tones(vec![(20.0, Some(-23.0))]),
        ),
        case(
            "3341-02",
            loudness(Measure::Steady, -33.0),
            Recipe::Tones(vec![(20.0, Some(-33.0))]),
        ),
        case(
            "3341-03",
            loudness(Measure::Integrated, -23.0),
            Recipe::Tones(vec![
                (10.0, Some(-36.0)),
                (60.0, Some(-23.0)),
                (10.0, Some(-36.0)),
            ]),
        ),
        case(
            "3341-04",
            loudness(Measure::Integrated, -23.0),
            Recipe::Tones(vec![
                (10.0, Some(-72.0)),
                (10.0, Some(-36.0)),
                (60.0, Some(-23.0)),
                (10.0, Some(-36.0)),
                (10.0, Some(-72.0)),
            ]),
        ),
        case(
            "3341-05",
            loudness(Measure::Integrated, -23.0),
            Recipe::Tones(vec![
                (20.0, Some(-26.0)),
                (20.1, Some(-20.0)),
                (20.0, Some(-26.0)),
            ]),
        ),
        case(
            "3341-09",
            loudness(Measure::ShortTermAfter { seconds: 3.0 }, -23.0),
            Recipe::Tones(repeat(&[(1.34, Some(-20.0)), (1.66, Some(-30.0))], 5)),
        ),
        case(
            "3341-12",
            loudness(Measure::MomentaryAfter { seconds: 1.0 }, -23.0),
            Recipe::Tones(repeat(&[(0.18, Some(-20.0)), (0.22, Some(-30.0))], 25)),
        ),
    ];

    for index in 0..20_u32 {
        let lead = f64::from(index);
        cases.push(case(
            &format!("3341-10-{:02}", index + 1),
            loudness(Measure::MaxShortTerm, -23.0),
            Recipe::Tones(vec![(lead * 0.15, None), (3.0, Some(-23.0)), (1.0, None)]),
        ));
        cases.push(case(
            &format!("3341-13-{:02}", index + 1),
            loudness(Measure::MaxMomentary, -23.0),
            Recipe::Tones(vec![(lead * 0.02, None), (0.4, Some(-23.0)), (1.0, None)]),
        ));
    }

    let true_peak = |dbtp| Expected::TruePeak { dbtp };
    let sines = [
        ("3341-15", 4, 0.5, 0.0, -6.0),
        ("3341-16", 4, 0.5, 45.0, -6.0),
        ("3341-17", 6, 0.5, 60.0, -6.0),
        ("3341-18", 8, 0.5, 67.5, -6.0),
        ("3341-19", 4, 1.41, 45.0, 3.0),
    ];
    for (id, divisor, peak, phase_degrees, dbtp) in sines {
        cases.push(case(
            id,
            true_peak(dbtp),
            Recipe::Sine {
                divisor,
                peak,
                phase_degrees,
            },
        ));
    }
    for (id, offset) in [
        ("3341-20", 0),
        ("3341-21", 1),
        ("3341-22", 2),
        ("3341-23", 3),
    ] {
        cases.push(case(id, true_peak(0.0), Recipe::Burst { offset }));
    }
    cases
}

#[must_use]
pub fn tech_3342() -> Vec<Case> {
    let pairs = [
        ("3342-01", vec![-20.0, -30.0], 10.0),
        ("3342-02", vec![-20.0, -15.0], 5.0),
        ("3342-03", vec![-40.0, -20.0], 20.0),
        ("3342-04", vec![-50.0, -35.0, -20.0, -35.0, -50.0], 15.0),
    ];
    pairs
        .into_iter()
        .map(|(id, levels, lu)| {
            let segments = levels
                .into_iter()
                .map(|level| (20.0, Some(level)))
                .collect();
            case(id, Expected::LoudnessRange { lu }, Recipe::Tones(segments))
        })
        .collect()
}

fn case(id: &str, expected: Expected, recipe: Recipe) -> Case {
    Case {
        id: id.to_owned(),
        expected,
        recipe,
    }
}

fn repeat(pattern: &[(f64, Option<f64>)], times: usize) -> Vec<(f64, Option<f64>)> {
    pattern
        .iter()
        .copied()
        .cycle()
        .take(pattern.len() * times)
        .collect()
}

fn tones(sample_rate: u32, segments: &[(f64, Option<f64>)]) -> Signal {
    let mut levels = Vec::new();
    for (seconds, dbfs) in segments {
        let peak = dbfs.map_or(0.0, amplitude);
        levels.resize(
            levels.len() + seconds_to_frames(sample_rate, *seconds),
            peak,
        );
    }
    let rate = f64::from(sample_rate);
    Signal::from_fn(sample_rate, CHANNELS, levels.len(), |frame, _| {
        let peak = levels.get(frame).copied().unwrap_or(0.0);
        peak * (TAU * TONE_HZ * index_to_float(frame) / rate).sin()
    })
}

fn tapered_sine(sample_rate: u32, divisor: u32, peak: f64, phase_degrees: f64) -> Signal {
    let frames = seconds_to_frames(sample_rate, TRUE_PEAK_SECONDS);
    let fade = seconds_to_frames(sample_rate, FADE_SECONDS);
    let phase = phase_degrees.to_radians();
    let step = TAU / f64::from(divisor);
    Signal::from_fn(sample_rate, CHANNELS, frames, |frame, _| {
        taper(frame, frames, fade) * peak * (step * index_to_float(frame) + phase).sin()
    })
}

// One fs/4 period at 1.0 spliced into an fs/6 sine at a rising zero crossing, built at 4 fs and decimated from `offset`
fn burst(sample_rate: u32, offset: usize) -> Result<Signal, Error> {
    let frames = seconds_to_frames(sample_rate, TRUE_PEAK_SECONDS);
    let high_frames = frames * OVERSAMPLING;
    let background_period = 6 * OVERSAMPLING;
    let burst_period = 4 * OVERSAMPLING;
    let burst_start = high_frames / 2 / background_period * background_period;
    let fade = seconds_to_frames(sample_rate, FADE_SECONDS) * OVERSAMPLING;

    let mut high = Vec::with_capacity(high_frames + burst_period);
    for index in 0..high_frames + burst_period {
        let value = if index < burst_start {
            0.5 * cycle(index, background_period)
        } else if index < burst_start + burst_period {
            cycle(index - burst_start, burst_period)
        } else {
            0.5 * cycle(index - burst_period, background_period)
        };
        high.push(value * taper(index, high_frames + burst_period, fade));
    }

    let taps = lowpass(0.45 / index_to_float(OVERSAMPLING))?;
    let half = LOWPASS_TAPS / 2;
    let mut decimated = Vec::with_capacity(frames);
    for frame in 0..frames {
        let center = frame * OVERSAMPLING + offset;
        let mut sum = 0.0;
        for (tap_index, tap) in taps.iter().enumerate() {
            let Some(position) = (center + tap_index).checked_sub(half) else {
                continue;
            };
            sum += tap * high.get(position).copied().unwrap_or(0.0);
        }
        decimated.push(sum);
    }
    Ok(Signal::from_fn(
        sample_rate,
        CHANNELS,
        frames,
        |frame, _| decimated.get(frame).copied().unwrap_or(0.0),
    ))
}

fn cycle(index: usize, period: usize) -> f64 {
    (TAU * index_to_float(index % period) / index_to_float(period)).sin()
}

// Blackman-windowed sinc, unity gain at DC; `cutoff` is a fraction of the sample rate
fn lowpass(cutoff: f64) -> Result<Vec<f64>, Error> {
    if !(0.0..0.5).contains(&cutoff) {
        return Err("lowpass cutoff must sit below Nyquist".into());
    }
    let last = index_to_float(LOWPASS_TAPS - 1);
    let center = last / 2.0;
    let mut taps: Vec<f64> = (0..LOWPASS_TAPS)
        .map(|index| {
            let position = index_to_float(index);
            let offset = position - center;
            let sinc = if offset == 0.0 {
                2.0 * cutoff
            } else {
                (TAU * cutoff * offset).sin() / (PI * offset)
            };
            let window = 0.42 - 0.5 * (TAU * position / last).cos()
                + 0.08 * (2.0 * TAU * position / last).cos();
            sinc * window
        })
        .collect();
    let gain: f64 = taps.iter().sum();
    for tap in &mut taps {
        *tap /= gain;
    }
    Ok(taps)
}

fn taper(index: usize, length: usize, fade: usize) -> f64 {
    let from_edge = index.min(length.saturating_sub(index + 1));
    if fade == 0 || from_edge >= fade {
        return 1.0;
    }
    0.5 - 0.5 * (PI * index_to_float(from_edge) / index_to_float(fade)).cos()
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Sample indices stay far below 2^52, where f64 is exact"
)]
fn index_to_float(value: usize) -> f64 {
    value as f64
}
