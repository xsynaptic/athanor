use fixture_gen::{Samples, Signal, seconds_to_frames};
use media_ingest::album::{self, TrackLoudness};
use media_ingest::measure::loudness::{Loudness, Meter, Reading};

const RATE: u32 = 44_100;
// Steady tones leave only the blocks straddling the join to move the merge
const STRADDLE_TOLERANCE_LU: f64 = 0.05;

fn values(signal: &Signal) -> Vec<f64> {
    let Samples::F64(values) = signal.to_f64().samples else {
        unreachable!()
    };
    values
}

fn measure(signal: &Signal, true_peak_dbtp: f64) -> Loudness {
    let mut meter = Meter::new(2, RATE).unwrap();
    meter.add(&values(signal)).unwrap();
    meter.finish(
        Reading::Value {
            value: true_peak_dbtp,
        },
        String::new(),
    )
}

// Through JSON, as etherloom stores and returns it
fn stored(loudness: &Loudness) -> TrackLoudness {
    serde_json::from_value(serde_json::to_value(loudness).unwrap()).unwrap()
}

fn tone(seconds: f64, frequency: f64, peak_dbfs: f64) -> Signal {
    Signal::sine(
        RATE,
        seconds_to_frames(RATE, seconds),
        &[frequency, frequency * 1.5],
        peak_dbfs,
    )
}

#[test]
fn a_single_track_album_reads_as_the_track() {
    let track = measure(&tone(20.0, 997.0, -6.0), -5.5);
    let album = album::album(&[stored(&track)]);
    assert_eq!(album.integrated_lufs, track.integrated_lufs);
    assert_eq!(album.range_lu, track.range_lu);
    assert_eq!(album.sample_peak_dbfs, track.sample_peak_dbfs);
    assert_eq!(album.true_peak_dbtp, Reading::Value { value: -5.5 });
}

#[test]
fn merged_histograms_read_as_the_joined_recording() {
    let loud = tone(30.0, 440.0, -3.0);
    let quiet = tone(45.0, 997.0, -18.0);
    let album = album::album(&[
        stored(&measure(&loud, -2.0)),
        stored(&measure(&quiet, -17.0)),
    ]);
    let joined = measure(&Signal::concat(&[loud, quiet]).unwrap(), 0.0);
    for (label, merged, whole) in [
        ("integrated", album.integrated_lufs, joined.integrated_lufs),
        ("range", album.range_lu, joined.range_lu),
    ] {
        let (Some(merged), Some(whole)) = (merged.value(), whole.value()) else {
            panic!("{label} absent");
        };
        assert!(
            (merged - whole).abs() <= STRADDLE_TOLERANCE_LU,
            "{label}: merged {merged:.3}, joined {whole:.3}"
        );
    }
    assert_eq!(album.true_peak_dbtp, Reading::Value { value: -2.0 });
}
