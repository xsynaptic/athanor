use std::path::PathBuf;

use fixture_gen::{Kind, Samples, Signal};
use media_ingest::notice::{RefusalCode, WarningCode};
use media_ingest::policy;
use media_ingest::probe::{Probed, Verdict};

#[expect(
    clippy::disallowed_methods,
    reason = "Probe reads a path, so the in-memory fixture goes to a scratch file"
)]
fn probe_bytes(directory: &str, name: &str, bytes: &[u8], policy: &policy::Policy) -> Probed {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(directory);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join(name);
    std::fs::write(&path, bytes).unwrap();
    media_ingest::probe::probe(&path, policy).unwrap()
}

fn probe_fixture(directory: &str, name: &str) -> Probed {
    let bytes = fixture_gen::build(name).unwrap().bytes;
    probe_bytes(directory, name, &bytes, &policy::DEFAULT)
}

fn refusal_code(probed: &Probed) -> Option<RefusalCode> {
    match &probed.verdict {
        Verdict::Refused { refusal } => Some(refusal.code),
        Verdict::Accepted { .. } => None,
    }
}

fn warnings(probed: &Probed) -> &[media_ingest::notice::Warning] {
    match &probed.verdict {
        Verdict::Accepted { warnings } => warnings,
        Verdict::Refused { .. } => &[],
    }
}

fn code_name(code: impl serde::Serialize) -> String {
    serde_json::to_value(code)
        .unwrap()
        .as_str()
        .unwrap()
        .to_owned()
}

// CAF writes 0 for ALAC and MP4 nothing, so each container must agree with what was encoded
#[test]
fn probe_reports_the_encoded_depth_of_every_valid_integer_fixture() {
    let mut checked = 0;
    for (name, kind) in fixture_gen::entries() {
        if kind != Kind::Valid {
            continue;
        }
        let fixture = fixture_gen::build(name).unwrap();
        let Samples::Int { bits, .. } = fixture.pcm.samples else {
            continue;
        };
        let probed = probe_bytes("probe-depth", name, &fixture.bytes, &policy::DEFAULT);
        assert_eq!(
            probed.report.bits_per_sample,
            Some(u32::from(bits)),
            "{name}"
        );
        assert_eq!(refusal_code(&probed), None, "{name}");
        checked += 1;
    }
    assert!(checked > 10);
}

// Each state a constructed report cannot vouch for, reached through Symphonia itself
#[test]
fn decode_only_states_get_their_code() {
    let mut checked = 0;
    for (name, kind) in fixture_gen::entries() {
        let Kind::Flagged { code } = kind else {
            continue;
        };
        let probed = probe_fixture("probe-flagged", name);
        let refused = refusal_code(&probed).map(code_name);
        let warned: Vec<String> = warnings(&probed)
            .iter()
            .map(|warning| code_name(warning.code))
            .collect();
        assert!(
            refused.as_deref() == Some(code) || warned.iter().any(|warning| warning == code),
            "{name}: expected {code}, got {:?} with warnings {warned:?}",
            probed.verdict
        );
        checked += 1;
    }
    assert_eq!(checked, 8);
}

#[test]
fn a_spent_decode_budget_refuses_as_decode_too_slow() {
    let mut spent = policy::DEFAULT;
    spent.decode_budget.grace_cpu_seconds = 0.0;
    spent.decode_budget.ceiling_cpu_seconds = 0.0;
    let bytes = fixture_gen::build("flac-s16.flac").unwrap().bytes;
    let probed = probe_bytes("probe-budget", "flac-s16.flac", &bytes, &spent);
    assert_eq!(refusal_code(&probed), Some(RefusalCode::DecodeTooSlow));
}

#[test]
fn a_short_tail_passes_only_on_a_whole_frame_with_its_md5_unset() {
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
        let probed = probe_bytes("probe-short-tail", name, &fixture.bytes, &policy::DEFAULT);
        assert_eq!(
            probed.report.claimed_frames,
            Some(claimed_frames as u64),
            "{name}"
        );
        let tail = warnings(&probed)
            .iter()
            .find(|notice| notice.code == WarningCode::TruncatedTail);
        if accepted {
            assert_eq!(refusal_code(&probed), None, "{name}");
            let missing = claimed_frames - fixture.pcm.frames();
            assert_eq!(
                tail.map(|notice| notice.detail.as_str()),
                Some(format!("{missing} of {claimed_frames} frames missing").as_str()),
                "{name}"
            );
            assert_eq!(
                probed.report.decoded_frames,
                fixture.pcm.frames() as u64,
                "{name}"
            );
        } else {
            assert_eq!(
                refusal_code(&probed),
                Some(RefusalCode::Truncated),
                "{name}"
            );
            assert!(tail.is_none(), "{name}");
        }
        checked += 1;
    }
    assert_eq!(checked, 3);
}

#[test]
fn a_rate_the_header_rules_out_is_refused_without_a_decode() {
    let signal = Signal::sine(22_050, 22_050, &[997.0, 1499.0], -3.0);
    let bytes = fixture_gen::wav_s16(&signal).unwrap();
    let probed = probe_bytes("probe-bytes", "low-rate.wav", &bytes, &policy::DEFAULT);
    assert_eq!(refusal_code(&probed), Some(RefusalCode::SampleRateTooLow));
    assert_eq!(probed.report.decoded_frames, 0);
    assert_eq!(probed.report.pcm_sha256, None);
}

// A plain WAV ends on its sample data, so the last four bytes are the last f32 sample
#[test]
fn a_non_finite_float_sample_is_refused_as_corrupt() {
    for (name, sample) in [("nan.wav", f32::NAN), ("infinite.wav", f32::INFINITY)] {
        let mut bytes = fixture_gen::build("wav-f32.wav").unwrap().bytes;
        let end = bytes.len();
        bytes[end - 4..].copy_from_slice(&sample.to_le_bytes());
        let probed = probe_bytes("probe-bytes", name, &bytes, &policy::DEFAULT);
        let Verdict::Refused { refusal } = probed.verdict else {
            panic!("{name}: accepted");
        };
        assert_eq!(refusal.code, RefusalCode::Corrupt, "{name}");
        assert_eq!(refusal.detail, "non-finite float sample", "{name}");
        assert_eq!(probed.report.peak_dbfs, None, "{name}");
    }
}

// Found by the mutation test: Symphonia 0.6.1's RIFF reader multiplies the claimed channel count in a `u16`
// When these turn into `too_many_channels`, Symphonia has fixed the overflow
#[test]
fn a_header_that_panics_the_reader_is_refused_as_corrupt() {
    let mut aiff = fixture_gen::build("aiff-s16.aiff").unwrap().bytes;
    aiff[20] = 0x80;
    let mut wav = fixture_gen::build("wav-s32.wav").unwrap().bytes;
    wav[22..24].copy_from_slice(&16_384_u16.to_le_bytes());
    for (name, bytes) in [
        ("aiff-32770-channels.aiff", aiff),
        ("wav-16384-channels.wav", wav),
    ] {
        let probed = probe_bytes("probe-panic", name, &bytes, &policy::DEFAULT);
        let Verdict::Refused { refusal } = probed.verdict else {
            panic!("{name}: accepted");
        };
        assert_eq!(refusal.code, RefusalCode::Corrupt, "{name}");
        assert!(
            refusal.detail.starts_with("decoder panicked: "),
            "{name}: {}",
            refusal.detail
        );
    }
}

// The decoder reads the cookie's depth, so a description that claims less must not steer the base onto passthrough
#[test]
fn alac_depth_is_the_cookie_s_not_the_caf_description_s() {
    let signal = Signal::sine(44_100, 44_100, &[997.0, 1499.0], -3.0);
    let bytes = fixture_gen::caf_alac_s24_claiming_16(&signal).unwrap();
    let probed = probe_bytes(
        "probe-bytes",
        "alac-s24-desc-16.caf",
        &bytes,
        &policy::DEFAULT,
    );
    assert_eq!(refusal_code(&probed), None);
    assert_eq!(probed.report.bits_per_sample, Some(24));
}

// The header walk runs before the first packet, so its CPU counts against the budget like the decode's
#[test]
fn a_header_walk_that_spends_the_budget_refuses_as_decode_too_slow() {
    let mut tight = policy::DEFAULT;
    tight.decode_budget.grace_cpu_seconds = 0.05;
    let signal = Signal::sine(44_100, 4_410, &[997.0, 1499.0], -3.0);
    let plain = fixture_gen::caf_s16_after_unknown_chunks(&signal, 0).unwrap();
    let probed = probe_bytes("probe-budget", "plain.caf", &plain, &tight);
    assert_eq!(refusal_code(&probed), None);
    let walked = fixture_gen::caf_s16_after_unknown_chunks(&signal, 1_000_000).unwrap();
    let probed = probe_bytes("probe-budget", "unknown-chunks.caf", &walked, &tight);
    assert_eq!(refusal_code(&probed), Some(RefusalCode::DecodeTooSlow));
}
