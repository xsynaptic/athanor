use std::path::PathBuf;

use fixture_gen::{Kind, Samples, Signal};
use media_ingest::policy;

// CAF writes 0 for ALAC and MP4 nothing, so each container must agree with what was encoded
#[test]
fn probe_reports_the_encoded_depth_of_every_valid_integer_fixture() {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("probe-depth");
    std::fs::create_dir_all(&directory).unwrap();
    let mut checked = 0;
    for (name, kind) in fixture_gen::entries() {
        if kind != Kind::Valid {
            continue;
        }
        let fixture = fixture_gen::build(name).unwrap();
        let Samples::Int { bits, .. } = fixture.pcm.samples else {
            continue;
        };
        let path = directory.join(name);
        #[expect(
            clippy::disallowed_methods,
            reason = "Probe reads a path, so the in-memory fixture goes to a scratch file"
        )]
        std::fs::write(&path, &fixture.bytes).unwrap();
        let report = media_ingest::probe::probe(&path, &policy::DEFAULT).unwrap();
        assert_eq!(report.bits_per_sample, Some(u32::from(bits)), "{name}");
        assert!(
            report.refusal.is_none(),
            "{name}: {:?}",
            report.refusal.map(|notice| notice.code)
        );
        checked += 1;
    }
    assert!(checked > 10);
}

#[test]
fn a_spent_decode_budget_refuses_as_decode_too_slow() {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("probe-budget");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join("flac-s16.flac");
    #[expect(
        clippy::disallowed_methods,
        reason = "Probe reads a path, so the in-memory fixture goes to a scratch file"
    )]
    std::fs::write(&path, fixture_gen::build("flac-s16.flac").unwrap().bytes).unwrap();
    let mut spent = policy::DEFAULT;
    spent.decode_budget.grace_cpu_seconds = 0.0;
    spent.decode_budget.ceiling_cpu_seconds = 0.0;
    let report = media_ingest::probe::probe(&path, &spent).unwrap();
    assert_eq!(
        report.refusal.map(|notice| notice.code),
        Some("decode_too_slow")
    );
}

#[test]
fn a_short_tail_passes_only_on_a_whole_frame_with_its_md5_unset() {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("probe-short-tail");
    std::fs::create_dir_all(&directory).unwrap();
    let mut checked = 0;
    for (name, kind) in fixture_gen::entries() {
        let Kind::ShortTail {
            claimed_frames,
            accepted,
        } = kind
        else {
            continue;
        };
        let fixture = fixture_gen::build(name).unwrap();
        let path = directory.join(name);
        #[expect(
            clippy::disallowed_methods,
            reason = "Probe reads a path, so the in-memory fixture goes to a scratch file"
        )]
        std::fs::write(&path, &fixture.bytes).unwrap();
        let report = media_ingest::probe::probe(&path, &policy::DEFAULT).unwrap();
        assert_eq!(report.claimed_frames, Some(claimed_frames as u64), "{name}");
        let tail = report
            .warnings
            .iter()
            .find(|notice| notice.code == "truncated_tail");
        if accepted {
            assert!(
                report.refusal.is_none(),
                "{name}: {:?}",
                report.refusal.map(|notice| notice.code)
            );
            let missing = claimed_frames - fixture.pcm.frames();
            assert_eq!(
                tail.map(|notice| notice.detail.as_str()),
                Some(format!("{missing} of {claimed_frames} frames missing").as_str()),
                "{name}"
            );
            assert_eq!(report.decoded_frames, fixture.pcm.frames() as u64, "{name}");
        } else {
            assert_eq!(
                report.refusal.map(|notice| notice.code),
                Some("truncated"),
                "{name}"
            );
            assert!(tail.is_none(), "{name}");
        }
        checked += 1;
    }
    assert_eq!(checked, 3);
}

#[expect(
    clippy::disallowed_methods,
    reason = "Probe reads a path, so the in-memory fixture goes to a scratch file"
)]
fn probe_bytes(name: &str, bytes: &[u8]) -> media_ingest::probe::Report {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join("probe-bytes");
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join(name);
    std::fs::write(&path, bytes).unwrap();
    media_ingest::probe::probe(&path, &policy::DEFAULT).unwrap()
}

#[test]
fn a_rate_the_header_rules_out_is_refused_without_a_decode() {
    let signal = Signal::sine(22_050, 22_050, &[997.0, 1499.0], -3.0);
    let report = probe_bytes("low-rate.wav", &fixture_gen::wav_s16(&signal).unwrap());
    assert_eq!(
        report.refusal.map(|notice| notice.code),
        Some("sample_rate_too_low")
    );
    assert_eq!(report.decoded_frames, 0);
}

// A plain WAV ends on its sample data, so the last four bytes are the last f32 sample
#[test]
fn a_non_finite_float_sample_is_refused_as_corrupt() {
    for (name, sample) in [("nan.wav", f32::NAN), ("infinite.wav", f32::INFINITY)] {
        let mut bytes = fixture_gen::build("wav-f32.wav").unwrap().bytes;
        let end = bytes.len();
        bytes[end - 4..].copy_from_slice(&sample.to_le_bytes());
        let refusal = probe_bytes(name, &bytes).refusal.unwrap();
        assert_eq!(refusal.code, "corrupt", "{name}");
        assert_eq!(refusal.detail, "non-finite float sample", "{name}");
    }
}
