use std::path::PathBuf;

use athanor::notice::{RefusalCode, WarningCode};
use athanor::policy;
use athanor::probe::{Md5, Probed, Verdict};
use fixture_gen::{Kind, Samples, Signal};

#[expect(
    clippy::disallowed_methods,
    reason = "Probe reads a path, so the in-memory fixture goes to a scratch file"
)]
fn probe_bytes(directory: &str, name: &str, bytes: &[u8], policy: &policy::Policy) -> Probed {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(directory);
    std::fs::create_dir_all(&directory).unwrap();
    let path = directory.join(name);
    std::fs::write(&path, bytes).unwrap();
    athanor::probe::probe(&path, policy).unwrap()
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

fn warnings(probed: &Probed) -> &[athanor::notice::Warning] {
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
    assert_eq!(probed.report.md5, Md5::NotApplicable);
}

// STREAMINFO's sample count is 36 bits, ending at byte 26 of a FLAC that opens with it
#[test]
fn a_length_the_header_rules_out_is_refused_without_a_decode() {
    let claimed = 13 * 3600 * 44_100_u64;
    let mut bytes = fixture_gen::build("flac-s16.flac").unwrap().bytes;
    bytes[21] = (bytes[21] & 0xf0) | u8::try_from(claimed >> 32).unwrap();
    bytes[22..26].copy_from_slice(&claimed.to_be_bytes()[4..]);
    let probed = probe_bytes("probe-bytes", "claims-13-h.flac", &bytes, &policy::DEFAULT);
    assert_eq!(probed.report.claimed_frames, Some(claimed));
    assert_eq!(refusal_code(&probed), Some(RefusalCode::TooLong));
    assert_eq!(probed.report.decoded_frames, 0);
    assert_eq!(probed.report.pcm_sha256, None);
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

// A lower claim would steer a 24-bit base onto passthrough and fail the redundancy check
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

#[test]
fn a_header_walk_that_spends_the_budget_refuses_as_decode_too_slow() {
    let mut tight = policy::DEFAULT;
    tight.decode_budget.grace_cpu_seconds = 0.005;
    let signal = Signal::sine(44_100, 4_410, &[997.0, 1499.0], -3.0);
    let plain = fixture_gen::caf_s16_after_unknown_chunks(&signal, 0).unwrap();
    let probed = probe_bytes("probe-budget", "plain.caf", &plain, &tight);
    assert_eq!(refusal_code(&probed), None);
    let walked = fixture_gen::caf_s16_after_unknown_chunks(&signal, 1_000_000).unwrap();
    let probed = probe_bytes("probe-budget", "unknown-chunks.caf", &walked, &tight);
    assert_eq!(refusal_code(&probed), Some(RefusalCode::DecodeTooSlow));
}

// `co64` is 4 bytes longer than `stco`, so every enclosing atom's size grows by 4
fn with_chunk_offset(m4a: &[u8], offset: u64) -> Vec<u8> {
    let at = |kind: &[u8; 4]| m4a.windows(4).position(|window| window == kind).unwrap() - 4;
    let mut bytes = m4a.to_vec();
    for kind in [b"moov", b"trak", b"mdia", b"minf", b"stbl"] {
        let size = at(kind)..at(kind) + 4;
        let grown = u32::from_be_bytes(bytes[size.clone()].try_into().unwrap()) + 4;
        bytes[size].copy_from_slice(&grown.to_be_bytes());
    }
    let mut co64 = 24_u32.to_be_bytes().to_vec();
    co64.extend(b"co64\0\0\0\0\0\0\0\x01");
    co64.extend(offset.to_be_bytes());
    let stco = at(b"stco");
    bytes.splice(stco..stco + 20, co64);
    bytes
}

// Some larger offsets, such as 2^63 + 2^20, trip an assert in Symphonia and are refused as `corrupt` instead
#[test]
fn a_chunk_offset_past_any_file_s_end_is_refused_as_truncated() {
    let m4a = fixture_gen::build("alac-s16.m4a").unwrap().bytes;
    for (name, offset) in [
        ("co64-2-44.m4a", 1 << 44),
        ("co64-2-63-5.m4a", (1 << 63) + 5),
    ] {
        let bytes = with_chunk_offset(&m4a, offset);
        let probed = probe_bytes("probe-bytes", name, &bytes, &policy::DEFAULT);
        assert_eq!(
            refusal_code(&probed),
            Some(RefusalCode::Truncated),
            "{name}: {:?}",
            probed.verdict
        );
    }
}
