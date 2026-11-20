use std::path::PathBuf;

use fixture_gen::{Kind, Samples};
use media_ingest::policy;

// Containers carry depth differently (CAF writes 0 for ALAC, MP4 nothing), so each must agree with what was encoded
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

// Unfinalized libFLAC encodes end on a whole frame short of their claim; a cut frame or a set MD5 says the file is damaged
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
