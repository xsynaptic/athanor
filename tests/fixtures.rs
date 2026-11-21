use std::io::Write;
use std::path::{Path, PathBuf};

use fixture_gen::ebu::{self, Expected};
use fixture_gen::{Fixture, Kind, Samples};
use media_ingest::notice::RefusalCode;
use media_ingest::policy;
use media_ingest::probe::{Md5, Probed, Verdict};
use sha2::{Digest, Sha256};

fn fixtures_of(kind: impl Fn(Kind) -> bool) -> Result<Vec<Fixture>, fixture_gen::Error> {
    fixture_gen::entries()
        .filter(|(_, entry_kind)| kind(*entry_kind))
        .map(|(name, _)| fixture_gen::build(name))
        .collect()
}

#[expect(
    clippy::disallowed_methods,
    reason = "Probe reads a path, so the in-memory fixture goes to a scratch file"
)]
fn probe(fixture: &Fixture) -> Probed {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("fixtures");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join(fixture.name);
    std::fs::write(&path, &fixture.bytes).unwrap();
    probe_path(&path)
}

fn probe_path(path: &Path) -> Probed {
    media_ingest::probe::probe(path, &policy::DEFAULT).unwrap()
}

fn refusal(probed: &Probed) -> Option<RefusalCode> {
    match &probed.verdict {
        Verdict::Refused { refusal } => Some(refusal.code),
        Verdict::Accepted { .. } => None,
    }
}

// Probe's layout: integers at the top of an `i32`, as Symphonia widens them, and floats at their own width
fn pcm_sha256(samples: &Samples, frames: usize, channels: u16) -> String {
    let count = frames * usize::from(channels);
    let mut hasher = Sha256::new();
    match samples {
        Samples::Int { bits, values } => {
            for value in values.iter().take(count) {
                hasher.update((value << (32 - bits)).to_le_bytes());
            }
        }
        Samples::F32(values) => {
            for value in values.iter().take(count) {
                hasher.update(value.to_le_bytes());
            }
        }
        Samples::F64(values) => {
            for value in values.iter().take(count) {
                hasher.update(value.to_le_bytes());
            }
        }
    }
    hasher
        .finalize()
        .iter()
        .flat_map(|byte| [byte >> 4, byte & 0xf])
        .filter_map(|nibble| char::from_digit(u32::from(nibble), 16))
        .collect()
}

#[test]
fn valid_fixtures_decode_to_exactly_their_samples() {
    let fixtures = fixtures_of(|kind| kind == Kind::Valid).unwrap();
    assert!(fixtures.len() > 20);
    for fixture in fixtures {
        let name = fixture.name;
        let probed = probe(&fixture);
        let report = &probed.report;
        assert_eq!(refusal(&probed), None, "{name}");
        assert_eq!(report.stopped_by, None, "{name}");
        assert_eq!(report.sample_rate, Some(fixture.pcm.sample_rate), "{name}");
        assert_eq!(
            report.channels,
            Some(usize::from(fixture.pcm.channels)),
            "{name}"
        );
        assert_ne!(report.md5, Md5::Mismatch, "{name}");
        assert_eq!(report.decoded_frames, fixture.pcm.frames() as u64, "{name}");
        assert_eq!(
            report.pcm_sha256,
            Some(pcm_sha256(
                &fixture.pcm.samples,
                fixture.pcm.frames(),
                fixture.pcm.channels
            )),
            "{name}: samples differ"
        );
    }
}

#[test]
fn lying_header_decodes_to_its_real_length() {
    let fixtures = fixtures_of(|kind| matches!(kind, Kind::LyingHeader { .. })).unwrap();
    assert!(!fixtures.is_empty());
    for fixture in fixtures {
        let Kind::LyingHeader { claimed_frames } = fixture.kind else {
            unreachable!()
        };
        let name = fixture.name;
        let report = probe(&fixture).report;
        assert_eq!(report.claimed_frames, Some(claimed_frames as u64), "{name}");
        assert_eq!(report.decoded_frames, fixture.pcm.frames() as u64, "{name}");
        assert_eq!(
            report.pcm_sha256,
            Some(pcm_sha256(
                &fixture.pcm.samples,
                fixture.pcm.frames(),
                fixture.pcm.channels
            )),
            "{name}"
        );
    }
}

#[test]
fn truncated_fixtures_decode_a_strict_prefix() {
    let fixtures = fixtures_of(|kind| kind == Kind::Truncated).unwrap();
    assert!(fixtures.len() >= 2);
    for fixture in fixtures {
        let name = fixture.name;
        let probed = probe(&fixture);
        let report = &probed.report;
        assert_eq!(refusal(&probed), Some(RefusalCode::Truncated), "{name}");
        assert_eq!(
            report.claimed_frames,
            Some(fixture.pcm.frames() as u64),
            "{name}"
        );
        let decoded = usize::try_from(report.decoded_frames).unwrap();
        assert!(decoded < fixture.pcm.frames(), "{name}: not short");
        assert!(decoded > 0, "{name}: nothing decoded");
        assert_eq!(
            report.pcm_sha256,
            Some(pcm_sha256(
                &fixture.pcm.samples,
                decoded,
                fixture.pcm.channels
            )),
            "{name}: not a prefix"
        );
    }
}

// Pins the RF64 refusal to the reason behind it: when this fails, Symphonia reads RF64 and the decision is due a revisit
#[test]
fn rf64_is_unreadable_by_symphonia() {
    let fixtures = fixtures_of(|kind| kind == Kind::Rf64).unwrap();
    assert!(!fixtures.is_empty());
    for fixture in fixtures {
        let probed = probe(&fixture);
        assert_eq!(
            refusal(&probed),
            Some(RefusalCode::UnsupportedFormat),
            "{}",
            fixture.name
        );
        assert!(probed.report.unopened.is_some(), "{}", fixture.name);
    }
}

fn sample_peak_dbfs(signal: &fixture_gen::Signal) -> f64 {
    let peak = signal
        .values
        .iter()
        .fold(0.0_f64, |peak, value| peak.max(value.abs()));
    20.0 * peak.log10()
}

#[test]
fn ebu_cases_build_finite_and_under_their_true_peak() {
    let cases: Vec<_> = ebu::tech_3341()
        .into_iter()
        .chain(ebu::tech_3342())
        .collect();
    assert_eq!(cases.len(), 7 + 40 + 9 + 4);
    for case in cases {
        let signal = case.signal(48_000).unwrap();
        let id = &case.id;
        assert!(signal.values.iter().all(|value| value.is_finite()), "{id}");
        let peak = sample_peak_dbfs(&signal);
        match case.expected {
            // A sample peak above the true peak means the signal is wrong; true-peak cases sit at or under it
            Expected::TruePeak { dbtp } => {
                assert!(
                    peak <= dbtp + ebu::TRUE_PEAK_ABOVE_DB,
                    "{id}: sample peak {peak:.2}"
                );
            }
            Expected::Loudness { .. } | Expected::LoudnessRange { .. } => {
                assert!(peak <= 0.0, "{id}: sample peak {peak:.2}");
            }
        }
    }
}

fn local_dir() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("fixtures/local")
}

// libtest captures print macros but not a direct write to stderr, so the skip always shows
fn skip(reason: &str) -> std::io::Result<()> {
    writeln!(std::io::stderr(), "skipped: {reason}")
}

#[test]
fn local_excerpts_decode_end_to_end_at_10_to_20_seconds() {
    let Ok(entries) = std::fs::read_dir(local_dir()) else {
        skip("fixtures/local/ is absent; run `cargo xtask local-fixtures`").unwrap();
        return;
    };
    let mut paths: Vec<_> = entries
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            path.extension()
                .is_some_and(|extension| extension == "flac" || extension == "wav")
        })
        .collect();
    paths.sort();
    if paths.is_empty() {
        skip("fixtures/local/ holds no excerpts; run `cargo xtask local-fixtures`").unwrap();
        return;
    }
    for path in paths {
        let name = path.display();
        let probed = probe_path(&path);
        let report = &probed.report;
        assert_eq!(refusal(&probed), None, "{name}");
        assert_eq!(report.stopped_by, None, "{name}");
        assert_ne!(report.md5, Md5::Mismatch, "{name}: checksum mismatch");
        assert_eq!(report.claimed_frames, Some(report.decoded_frames), "{name}");
        let seconds = f64::from(u32::try_from(report.decoded_frames).unwrap())
            / f64::from(report.sample_rate.unwrap());
        assert!((10.0..=20.0).contains(&seconds), "{name}: {seconds:.2} s");
    }
}
