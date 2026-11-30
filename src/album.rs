use std::io;
use std::path::Path;

use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use crate::caller;
use crate::measure::loudness::{Absence, Histogram, Reading};

#[derive(Deserialize)]
pub struct TrackLoudness {
    gating_histogram: Histogram,
    short_term_histogram: Histogram,
    sample_peak_dbfs: Reading,
    true_peak_dbtp: Reading,
}

#[derive(Serialize, JsonSchema)]
pub struct Album {
    pub(crate) tracks: usize,
    pub integrated_lufs: Reading,
    pub range_lu: Reading,
    pub sample_peak_dbfs: Reading,
    pub true_peak_dbtp: Reading,
}

// Merged histograms gate the release as one programme rather than averaging its tracks
#[must_use]
pub fn album(tracks: &[TrackLoudness]) -> Album {
    let mut gating = Histogram::default();
    let mut short_term = Histogram::default();
    for track in tracks {
        gating.merge(&track.gating_histogram);
        short_term.merge(&track.short_term_histogram);
    }
    let loudest = |read: fn(&TrackLoudness) -> Reading| {
        let peak = tracks
            .iter()
            .filter_map(|track| read(track).value())
            .reduce(f64::max);
        Reading::from_value(peak, Absence::DigitalSilence)
    };
    Album {
        tracks: tracks.len(),
        integrated_lufs: Reading::from_value(gating.integrated(), Absence::BelowAbsoluteGate),
        range_lu: Reading::from_value(short_term.range(), Absence::BelowAbsoluteGate),
        sample_peak_dbfs: loudest(|track| track.sample_peak_dbfs),
        true_peak_dbtp: loudest(|track| track.true_peak_dbtp),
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

/// # Errors
/// The caller's when the manifest is missing or is not from an accepted ingest, the host's when reading it fails
pub fn read_manifest(path: &Path) -> io::Result<TrackLoudness> {
    let manifest: Manifest = caller::read_json(path)?;
    Ok(manifest.measurements.loudness)
}
