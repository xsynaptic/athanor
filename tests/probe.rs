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
