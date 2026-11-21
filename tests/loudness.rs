use fixture_gen::ebu::{self, Expected, Measure};
use media_ingest::measure::loudness::{Absence, Meter, Reading};

const RATE: u32 = 44_100;
// A 400 ms window lands within 0.5 ms of a burst at a 1 ms hop, a 3 s window within 5 ms at 10 ms; both under 0.01 dB
const MOMENTARY_HOP_FRAMES: usize = 44;
const SHORT_TERM_HOP_FRAMES: usize = 441;
const BLOCK_FRAMES: usize = 4410;
// The histogram's integrated and the crate's must agree; anything looser hides a misread block
const SAME_READING: f64 = 1e-6;

struct Run {
    meter: Meter,
    max_momentary: f64,
    max_short_term: f64,
    momentary: Vec<(f64, f64)>,
    short_term: Vec<(f64, f64)>,
}

#[expect(clippy::cast_precision_loss, reason = "Frame counts in a test signal")]
fn run(values: &[f64], channels: usize, hop_frames: usize) -> Run {
    let mut meter = Meter::new(channels, RATE).unwrap();
    let mut max_momentary = f64::NEG_INFINITY;
    let mut max_short_term = f64::NEG_INFINITY;
    let mut momentary_readings = Vec::new();
    let mut short_term_readings = Vec::new();
    let mut frames = 0;
    for chunk in values.chunks(hop_frames * channels) {
        meter.add(chunk).unwrap();
        let before = frames;
        frames += chunk.len() / channels;
        let momentary = meter.momentary().unwrap();
        // The 3 s window costs 7.5 times the momentary one per query, and the momentary hop does not need it
        let short_term = if hop_frames >= SHORT_TERM_HOP_FRAMES {
            meter.short_term().unwrap()
        } else {
            f64::NEG_INFINITY
        };
        max_momentary = max_momentary.max(momentary);
        max_short_term = max_short_term.max(short_term);
        if frames / BLOCK_FRAMES > before / BLOCK_FRAMES {
            let seconds = frames as f64 / f64::from(RATE);
            momentary_readings.push((seconds, momentary));
            short_term_readings.push((seconds, short_term));
        }
    }
    Run {
        meter,
        max_momentary,
        max_short_term,
        momentary: momentary_readings,
        short_term: short_term_readings,
    }
}

fn assert_near(id: &str, label: &str, measured: f64, expected: f64, tolerance: f64) {
    assert!(
        (measured - expected).abs() <= tolerance,
        "{id} {label}: measured {measured:.3}, expected {expected:.3} ± {tolerance}"
    );
}

#[test]
fn the_meter_meets_tech_3341_and_3342_at_44_1_khz() {
    let mut checked = 0;
    for case in ebu::tech_3341().into_iter().chain(ebu::tech_3342()) {
        let signal = case.signal(RATE).unwrap();
        let channels = usize::from(signal.channels);
        let hop = match case.expected {
            Expected::Loudness {
                measure: Measure::MaxMomentary,
                ..
            } => MOMENTARY_HOP_FRAMES,
            Expected::Loudness {
                measure: Measure::MaxShortTerm,
                ..
            } => SHORT_TERM_HOP_FRAMES,
            Expected::Loudness { .. }
            | Expected::TruePeak { .. }
            | Expected::LoudnessRange { .. } => BLOCK_FRAMES,
        };
        let result = run(&signal.values, channels, hop);
        let id = case.id.as_str();
        let integrated = result.meter.integrated().value();
        if let (Some(ours), Some(theirs)) = (integrated, result.meter.crate_integrated()) {
            assert_near(id, "histogram integrated", ours, theirs, SAME_READING);
        }
        let tolerance = ebu::LOUDNESS_TOLERANCE_LU;
        match case.expected {
            Expected::Loudness { measure, lufs } => match measure {
                Measure::Steady => {
                    let (_, momentary) = *result.momentary.last().unwrap();
                    let (_, short_term) = *result.short_term.last().unwrap();
                    assert_near(id, "momentary", momentary, lufs, tolerance);
                    assert_near(id, "short-term", short_term, lufs, tolerance);
                    assert_near(id, "integrated", integrated.unwrap(), lufs, tolerance);
                }
                Measure::Integrated => {
                    assert_near(id, "integrated", integrated.unwrap(), lufs, tolerance);
                }
                Measure::ShortTermAfter { seconds } => {
                    for (at, reading) in result.short_term.iter().filter(|(at, _)| *at >= seconds) {
                        assert_near(
                            id,
                            &format!("short-term at {at:.1} s"),
                            *reading,
                            lufs,
                            tolerance,
                        );
                    }
                }
                Measure::MomentaryAfter { seconds } => {
                    for (at, reading) in result.momentary.iter().filter(|(at, _)| *at >= seconds) {
                        assert_near(
                            id,
                            &format!("momentary at {at:.1} s"),
                            *reading,
                            lufs,
                            tolerance,
                        );
                    }
                }
                Measure::MaxShortTerm => {
                    assert_near(id, "max short-term", result.max_short_term, lufs, tolerance);
                }
                Measure::MaxMomentary => {
                    assert_near(id, "max momentary", result.max_momentary, lufs, tolerance);
                }
            },
            // True peak runs through ffmpeg's soxr, so the toolbox measures these cases
            Expected::TruePeak { .. } => continue,
            Expected::LoudnessRange { lu } => {
                let ours = result.meter.range().value().unwrap();
                assert_near(id, "range", ours, lu, ebu::LOUDNESS_RANGE_TOLERANCE_LU);
            }
        }
        checked += 1;
    }
    assert_eq!(checked, 7 + 40 + 4);
}

#[test]
fn silence_and_short_signals_read_absent_with_a_reason() {
    let silence = vec![0.0; 2 * 5 * RATE as usize];
    let meter = run(&silence, 2, BLOCK_FRAMES).meter;
    assert_eq!(
        meter.integrated(),
        Reading::absent(Absence::BelowAbsoluteGate)
    );
    assert_eq!(meter.range(), Reading::absent(Absence::BelowAbsoluteGate));
    assert_eq!(
        meter.sample_peak(),
        Reading::absent(Absence::DigitalSilence)
    );

    let tone: Vec<f64> = (0..2 * 13_230)
        .map(|index| 0.5 * (f64::from(index / 2) * 0.1).sin())
        .collect();
    let short = run(&tone, 2, BLOCK_FRAMES).meter;
    assert_eq!(
        short.integrated(),
        Reading::absent(Absence::ShorterThanGatingBlock),
        "0.3 s has no gating block"
    );
    assert_eq!(
        short.range(),
        Reading::absent(Absence::ShorterThanShortTermBlock)
    );
    assert!(short.sample_peak().value().is_some());
}
