use std::collections::BTreeSet;
use std::fs::OpenOptions;
use std::io::{self, BufWriter, Seek, SeekFrom, Write};
use std::path::Path;
use std::thread;

use schemars::JsonSchema;
use serde::Serialize;

use crate::decode::{self, Decoder, Samples};
use crate::measure::{Analysis, join};
use crate::policy::AnalyzerPolicy;
use crate::scratch::Scratch;
use crate::subprocess::{self, run};

const QM_BEATS: &str = "qm-beats";
const KEYDETECT: &str = "keydetect";
const WAV_HEADER_BYTES: u32 = 44;
const WINDOW_BEATS: usize = 16;
// A window this far off the median is a missed or doubled beat, not drift
const INLIER_RATIO: f64 = 0.04;
const MIN_INLIER_WINDOWS: usize = 8;

#[derive(Serialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Bpm {
    Value {
        analyzer: String,
        bpm: f64,
        detected_bpm: f64,
        fold_range_bpm: [f64; 2],
        beats: usize,
        stability: Stability,
    },
    Absent {
        analyzer: String,
        reason: BpmAbsence,
    },
}

#[derive(Serialize, JsonSchema, Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub(crate) enum BpmAbsence {
    LongerThanAnalyzerCap,
    TooFewSteadyBeats,
}

#[derive(Serialize, JsonSchema, Clone, Copy, Debug)]
pub(crate) struct Stability {
    pub(crate) window_spread_bpm: f64,
    pub(crate) drift_bpm: f64,
    pub(crate) inlier_share: f64,
}

#[derive(Serialize, JsonSchema)]
#[serde(tag = "state", rename_all = "snake_case")]
pub(crate) enum Key {
    Value {
        analyzer: String,
        tonic: String,
        mode: String,
    },
    Absent {
        analyzer: String,
        reason: KeyAbsence,
    },
}

#[derive(Serialize, JsonSchema, Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub(crate) enum KeyAbsence {
    LongerThanAnalyzerCap,
    Silence,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct Tempo {
    pub(crate) bpm: f64,
    pub(crate) stability: Stability,
}

pub(crate) fn analyze(
    base: &Path,
    out: &Path,
    wanted: &BTreeSet<Analysis>,
    policy: &AnalyzerPolicy,
) -> io::Result<(Option<Bpm>, Option<Key>)> {
    let version_of = |analysis: Analysis, program: &str| {
        wanted
            .contains(&analysis)
            .then(|| subprocess::version(program, "--version"))
            .transpose()
    };
    let bpm_analyzer = version_of(Analysis::Bpm, QM_BEATS)?;
    let key_analyzer = version_of(Analysis::Key, KEYDETECT)?;
    let wav = Scratch::new(out.join("analysis.wav"));
    let written = write_mono_wav(base, wav.path(), policy.max_seconds)?;
    let Some(()) = written else {
        return Ok((
            bpm_analyzer.map(|analyzer| Bpm::Absent {
                analyzer,
                reason: BpmAbsence::LongerThanAnalyzerCap,
            }),
            key_analyzer.map(|analyzer| Key::Absent {
                analyzer,
                reason: KeyAbsence::LongerThanAnalyzerCap,
            }),
        ));
    };
    let wav_arg = wav.path().to_string_lossy().into_owned();
    let (bpm, key) = thread::scope(|scope| {
        let key = key_analyzer.map(|analyzer| {
            let wav_arg = &wav_arg;
            scope.spawn(move || {
                key_reading(&run(KEYDETECT, std::slice::from_ref(wav_arg))?, analyzer)
            })
        });
        let bpm = bpm_analyzer.map(|analyzer| {
            let beats = run(QM_BEATS, std::slice::from_ref(&wav_arg))?;
            bpm(&beats, analyzer, policy.bpm_fold_low)
        });
        (bpm, key.map(|handle| join(handle, KEYDETECT)))
    });
    Ok((bpm.transpose()?, key.transpose()?))
}

fn bpm(finished: &subprocess::Finished, analyzer: String, fold_low: f64) -> io::Result<Bpm> {
    if !finished.succeeded() {
        return Err(finished.failure(QM_BEATS));
    }
    let beats: Vec<f64> = String::from_utf8_lossy(&finished.stdout)
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect();
    let Some(tempo) = tempo(&beats) else {
        return Ok(Bpm::Absent {
            analyzer,
            reason: BpmAbsence::TooFewSteadyBeats,
        });
    };
    Ok(Bpm::Value {
        analyzer,
        bpm: thousandths(fold(tempo.bpm, fold_low)),
        detected_bpm: thousandths(tempo.bpm),
        fold_range_bpm: [fold_low, fold_low * 2.0],
        beats: beats.len(),
        stability: Stability {
            window_spread_bpm: thousandths(tempo.stability.window_spread_bpm),
            drift_bpm: thousandths(tempo.stability.drift_bpm),
            inlier_share: thousandths(tempo.stability.inlier_share),
        },
    })
}

fn key_reading(finished: &subprocess::Finished, analyzer: String) -> io::Result<Key> {
    if !finished.succeeded() {
        return Err(finished.failure(KEYDETECT));
    }
    let stdout = String::from_utf8_lossy(&finished.stdout);
    if stdout.trim().is_empty() {
        return Ok(Key::Absent {
            analyzer,
            reason: KeyAbsence::Silence,
        });
    }
    let parsed: serde_json::Value =
        serde_json::from_str(stdout.trim()).map_err(io::Error::other)?;
    let field = |name: &str| {
        parsed
            .get(name)
            .and_then(serde_json::Value::as_str)
            .map(str::to_owned)
            .ok_or_else(|| io::Error::other(format!("{KEYDETECT}: no {name} in {stdout}")))
    };
    Ok(Key::Value {
        analyzer,
        tonic: field("tonic")?,
        mode: field("mode")?,
    })
}

// Gives up while writing once past the cap, so a 12 h base never lands on disk whole
fn write_mono_wav(base: &Path, path: &Path, max_seconds: f64) -> io::Result<Option<()>> {
    let (mut decoder, spec) = decode::open_known(base)?;
    let (rate, channels) = (spec.rate, spec.channels);
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "The cap is a policy value of hours at most"
    )]
    let max_frames = (max_seconds * f64::from(rate)) as u64;
    let file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(path)?;
    let mut writer = BufWriter::with_capacity(1 << 20, file);
    writer.write_all(&wav_header(rate, 0))?;
    if write_mono(&mut decoder, channels, max_frames, &mut writer)?.is_none() {
        return Ok(None);
    }
    let data_bytes = u32::try_from(decoder.frames() * 2).map_err(io::Error::other)?;
    let mut file = writer
        .into_inner()
        .map_err(io::IntoInnerError::into_error)?;
    file.seek(SeekFrom::Start(0))?;
    file.write_all(&wav_header(rate, data_bytes))?;
    file.sync_all()?;
    Ok(Some(()))
}

fn write_mono(
    decoder: &mut Decoder,
    channels: usize,
    max_frames: u64,
    out: &mut dyn Write,
) -> io::Result<Option<()>> {
    while let Some(chunk) = decoder.next()? {
        let Samples::Int(wide) = chunk.samples else {
            return Err(io::Error::other("base decodes to float samples"));
        };
        for frame in wide.chunks_exact(channels) {
            let sum: i32 = frame.iter().map(|sample| sample >> 16).sum();
            let channel_count = i32::try_from(channels).unwrap_or(1);
            let mono = i16::try_from(sum / channel_count).unwrap_or_default();
            out.write_all(&mono.to_le_bytes())?;
        }
        if decoder.frames() > max_frames {
            return Ok(None);
        }
    }
    decoder.require_md5()?;
    Ok(Some(()))
}

fn wav_header(rate: u32, data_bytes: u32) -> Vec<u8> {
    let mut header = Vec::with_capacity(44);
    header.extend(b"RIFF");
    header.extend((WAV_HEADER_BYTES - 8 + data_bytes).to_le_bytes());
    header.extend(b"WAVEfmt ");
    header.extend(16_u32.to_le_bytes());
    header.extend(1_u16.to_le_bytes());
    header.extend(1_u16.to_le_bytes());
    header.extend(rate.to_le_bytes());
    header.extend((rate * 2).to_le_bytes());
    header.extend(2_u16.to_le_bytes());
    header.extend(16_u16.to_le_bytes());
    header.extend(b"data");
    header.extend(data_bytes.to_le_bytes());
    header
}

fn thousandths(value: f64) -> f64 {
    (value * 1000.0).round() / 1000.0
}

#[must_use]
fn fold(bpm: f64, low: f64) -> f64 {
    if !(bpm > 0.0 && low > 0.0) {
        return bpm;
    }
    let mut folded = bpm;
    while folded < low {
        folded *= 2.0;
    }
    while folded >= low * 2.0 {
        folded /= 2.0;
    }
    folded
}

// The mean of the inlier windows, since one window's tempo is quantized by the tracker's 11.6 ms grid
#[must_use]
fn tempo(beats: &[f64]) -> Option<Tempo> {
    let windows = window_tempos(beats);
    let center = median(windows.iter().map(|(_, bpm)| *bpm).collect())?;
    let inliers: Vec<(f64, f64)> = windows
        .iter()
        .copied()
        .filter(|(_, bpm)| (bpm - center).abs() <= center * INLIER_RATIO)
        .collect();
    if inliers.len() < MIN_INLIER_WINDOWS {
        return None;
    }
    let count = usize_to_float(inliers.len());
    let mean_time = inliers.iter().map(|(time, _)| time).sum::<f64>() / count;
    let mean_bpm = inliers.iter().map(|(_, bpm)| bpm).sum::<f64>() / count;
    let covariance: f64 = inliers
        .iter()
        .map(|(time, bpm)| (time - mean_time) * (bpm - mean_bpm))
        .sum();
    let variance: f64 = inliers
        .iter()
        .map(|(time, _)| (time - mean_time).powi(2))
        .sum();
    let span = inliers.last()?.0 - inliers.first()?.0;
    let mut sorted: Vec<f64> = inliers.iter().map(|(_, bpm)| *bpm).collect();
    sorted.sort_by(f64::total_cmp);
    let drift = if variance > 0.0 {
        covariance / variance * span
    } else {
        0.0
    };
    Some(Tempo {
        bpm: mean_bpm,
        stability: Stability {
            window_spread_bpm: quantile(&sorted, 0.75)? - quantile(&sorted, 0.25)?,
            drift_bpm: drift,
            inlier_share: count / usize_to_float(windows.len()),
        },
    })
}

fn window_tempos(beats: &[f64]) -> Vec<(f64, f64)> {
    let window_beats = usize_to_float(WINDOW_BEATS);
    beats
        .windows(WINDOW_BEATS + 1)
        .filter_map(|window| {
            let first = window.first()?;
            let last = window.last()?;
            let span = last - first;
            (span > 0.0).then(|| (f64::midpoint(*first, *last), 60.0 * window_beats / span))
        })
        .collect()
}

fn median(mut values: Vec<f64>) -> Option<f64> {
    values.sort_by(f64::total_cmp);
    let middle = values.len() / 2;
    if values.is_empty() {
        return None;
    }
    if values.len() % 2 == 1 {
        return values.get(middle).copied();
    }
    Some(f64::midpoint(
        *values.get(middle - 1)?,
        *values.get(middle)?,
    ))
}

fn quantile(sorted: &[f64], fraction: f64) -> Option<f64> {
    #[expect(
        clippy::cast_possible_truncation,
        clippy::cast_sign_loss,
        reason = "The index is within the slice, which a fraction of 0 to 1 keeps"
    )]
    let index = (usize_to_float(sorted.len().saturating_sub(1)) * fraction).round() as usize;
    sorted.get(index).copied()
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Beat and window counts stay far below 2^52"
)]
fn usize_to_float(value: usize) -> f64 {
    value as f64
}

#[cfg(test)]
mod tests {
    use std::{env, fs, process};

    use super::*;
    use crate::fault::{self, Class};
    use crate::policy;

    #[test]
    fn a_base_whose_md5_does_not_match_is_never_analyzed() {
        for (name, max_frames, expected) in [
            ("flac-s16.flac", u64::MAX, Ok(Some(()))),
            ("flac-md5-mismatch.flac", u64::MAX, Err(Class::Internal)),
            ("flac-md5-unset.flac", u64::MAX, Err(Class::Internal)),
            ("flac-md5-mismatch.flac", 0, Ok(None)),
        ] {
            let (mut decoder, spec) = decode::open_fixture(name);
            let written = write_mono(&mut decoder, spec.channels, max_frames, &mut io::sink());
            let class = written.as_ref().map(|done| *done).map_err(fault::class);
            assert_eq!(class, expected, "{name}: {written:?}");
        }
    }

    #[expect(
        clippy::disallowed_methods,
        reason = "The base is an input here, and `analyze` reads it from a path"
    )]
    #[test]
    fn a_base_that_fails_partway_leaves_no_working_file() {
        let out = env::temp_dir().join(format!("athanor-musical-{}", process::id()));
        fs::create_dir_all(&out).unwrap();
        let base = out.join("base.flac");
        let bytes = fixture_gen::build("flac-md5-mismatch.flac").unwrap().bytes;
        fs::write(&base, bytes).unwrap();
        let analyzed = analyze(&base, &out, &BTreeSet::new(), &policy::DEFAULT.analyzers);
        let left: Vec<_> = fs::read_dir(&out)
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .collect();
        fs::remove_dir_all(&out).unwrap();
        assert!(analyzed.is_err());
        assert_eq!(left, ["base.flac"]);
    }

    #[test]
    fn fold_moves_by_octaves_into_the_range() {
        assert!((fold(72.6, 80.0) - 145.2).abs() < 1e-9);
        assert!((fold(304.0, 80.0) - 152.0).abs() < 1e-9);
        assert!((fold(160.0, 80.0) - 80.0).abs() < 1e-9);
    }

    #[test]
    fn a_missed_beat_does_not_move_the_tempo() {
        let period = 60.0 / 140.0;
        let mut beats: Vec<f64> = (0..200).map(|index| f64::from(index) * period).collect();
        beats.remove(100);
        let tempo = tempo(&beats).unwrap();
        assert!((tempo.bpm - 140.0).abs() < 0.001, "{}", tempo.bpm);
        assert!(tempo.stability.drift_bpm.abs() < 0.01);
    }

    #[test]
    fn a_steady_rise_reads_as_drift() {
        let mut beats = Vec::new();
        let mut time = 0.0;
        for index in 0..400 {
            beats.push(time);
            time += 60.0 / (140.0 + 1.5 * f64::from(index) / 400.0);
        }
        let tempo = tempo(&beats).unwrap();
        assert!(
            (tempo.stability.drift_bpm - 1.5).abs() < 0.1,
            "{}",
            tempo.stability.drift_bpm
        );
    }
}
