use std::io;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::measure::loudness::{Histogram, Reading};

#[derive(Deserialize)]
#[serde(untagged)]
enum Stored {
    Value(f64),
    Absent(#[expect(dead_code, reason = "Only its presence matters")] String),
}

impl Stored {
    fn value(&self) -> Option<f64> {
        match self {
            Self::Value(value) => Some(*value),
            Self::Absent(_) => None,
        }
    }
}

// The loudness block of a track's ingest manifest, as etherloom stores it
#[derive(Deserialize)]
pub struct TrackLoudness {
    gating_histogram: Histogram,
    short_term_histogram: Histogram,
    sample_peak_dbfs: Stored,
    true_peak_dbtp: Stored,
}

#[derive(Serialize)]
pub struct Album {
    pub tracks: usize,
    pub integrated_lufs: Reading,
    pub range_lu: Reading,
    pub sample_peak_dbfs: Reading,
    pub true_peak_dbtp: Reading,
}

// The release as one recording: merged histograms gate as one programme, and the peak is the loudest track's
#[must_use]
pub fn album(tracks: &[TrackLoudness]) -> Album {
    let mut gating = Histogram::default();
    let mut short_term = Histogram::default();
    for track in tracks {
        gating.merge(&track.gating_histogram);
        short_term.merge(&track.short_term_histogram);
    }
    let loudest = |read: fn(&TrackLoudness) -> &Stored| {
        tracks
            .iter()
            .filter_map(|track| read(track).value())
            .reduce(f64::max)
            .map_or(Reading::Absent("digital silence"), Reading::Value)
    };
    Album {
        tracks: tracks.len(),
        integrated_lufs: gating.integrated().map_or(
            Reading::Absent("no block above the absolute gate"),
            Reading::Value,
        ),
        range_lu: short_term.range().map_or(
            Reading::Absent("no block above the absolute gate"),
            Reading::Value,
        ),
        sample_peak_dbfs: loudest(|track| &track.sample_peak_dbfs),
        true_peak_dbtp: loudest(|track| &track.true_peak_dbtp),
    }
}

#[derive(Deserialize)]
struct Manifest {
    measurements: ManifestMeasurements,
}

#[derive(Deserialize)]
struct ManifestMeasurements {
    loudness: TrackLoudness,
}

#[expect(
    clippy::missing_errors_doc,
    reason = "Prototype; step 4 narrows the public surface"
)]
pub fn read_manifest(path: &Path) -> io::Result<TrackLoudness> {
    let manifest: Manifest = serde_json::from_slice(&std::fs::read(path)?)?;
    Ok(manifest.measurements.loudness)
}
