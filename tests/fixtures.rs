use std::io::{Cursor, Write};
use std::path::PathBuf;

use fixture_gen::ebu::{self, Expected};
use fixture_gen::{Fixture, Kind, Pcm, Samples};
use symphonia::core::audio::Channels;
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::errors::Error as DecodeError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;

struct Decoded {
    sample_rate: Option<u32>,
    channels: Option<usize>,
    claimed_frames: Option<u64>,
    samples: Samples,
    stopped_by: Option<DecodeError>,
    verified: Option<bool>,
}

// Probe failures return Err; mid-stream failures keep what decoded so truncation can be inspected
fn decode(bytes: Vec<u8>, expected: &Pcm) -> Result<Decoded, DecodeError> {
    let stream = MediaSourceStream::new(
        Box::new(Cursor::new(bytes)),
        MediaSourceStreamOptions::default(),
    );
    let mut format = symphonia::default::get_probe().probe(
        &Hint::new(),
        stream,
        FormatOptions::default(),
        MetadataOptions::default(),
    )?;
    let track = format
        .default_track(TrackType::Audio)
        .ok_or(DecodeError::Unsupported("no audio track"))?;
    let track_id = track.id;
    let claimed_frames = track.num_frames;
    let params = track
        .codec_params
        .as_ref()
        .and_then(|params| params.audio())
        .ok_or(DecodeError::Unsupported("no audio codec parameters"))?
        .clone();
    let mut decoder = symphonia::default::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default().verify(true))?;

    let mut samples = match &expected.samples {
        Samples::Int { bits, .. } => Samples::Int {
            bits: *bits,
            values: Vec::new(),
        },
        Samples::F32(_) => Samples::F32(Vec::new()),
        Samples::F64(_) => Samples::F64(Vec::new()),
    };
    let mut stopped_by = None;
    loop {
        let packet = match format.next_packet() {
            Ok(Some(packet)) => packet,
            Ok(None) => break,
            Err(error) => {
                stopped_by = Some(error);
                break;
            }
        };
        if packet.track_id != track_id {
            continue;
        }
        let buffer = match decoder.decode(&packet) {
            Ok(buffer) => buffer,
            Err(error) => {
                stopped_by = Some(error);
                break;
            }
        };
        // Symphonia widens integer samples to the top of an i32
        match &mut samples {
            Samples::Int { bits, values } => {
                let mut scratch: Vec<i32> = Vec::new();
                buffer.copy_to_vec_interleaved(&mut scratch);
                values.extend(scratch.into_iter().map(|value| value >> (32 - *bits)));
            }
            Samples::F32(values) => {
                let mut scratch: Vec<f32> = Vec::new();
                buffer.copy_to_vec_interleaved(&mut scratch);
                values.extend(scratch);
            }
            Samples::F64(values) => {
                let mut scratch: Vec<f64> = Vec::new();
                buffer.copy_to_vec_interleaved(&mut scratch);
                values.extend(scratch);
            }
        }
    }
    Ok(Decoded {
        sample_rate: params.sample_rate,
        channels: params.channels.as_ref().map(Channels::count),
        claimed_frames,
        samples,
        stopped_by,
        verified: decoder.finalize().verify_ok,
    })
}

fn fixtures_of(kind: impl Fn(Kind) -> bool) -> Result<Vec<Fixture>, fixture_gen::Error> {
    fixture_gen::entries()
        .filter(|(_, entry_kind)| kind(*entry_kind))
        .map(|(name, _)| fixture_gen::build(name))
        .collect()
}

fn same_samples(left: &Samples, right: &Samples) -> bool {
    match (left, right) {
        (Samples::F32(left), Samples::F32(right)) => left
            .iter()
            .map(|value| value.to_bits())
            .eq(right.iter().map(|value| value.to_bits())),
        (Samples::F64(left), Samples::F64(right)) => left
            .iter()
            .map(|value| value.to_bits())
            .eq(right.iter().map(|value| value.to_bits())),
        _ => left == right,
    }
}

fn is_prefix(short: &Samples, long: &Samples) -> bool {
    match (short, long) {
        (Samples::Int { values: short, .. }, Samples::Int { values: long, .. }) => {
            long.starts_with(short)
        }
        _ => false,
    }
}

#[test]
fn valid_fixtures_decode_to_exactly_their_samples() {
    let fixtures = fixtures_of(|kind| kind == Kind::Valid).unwrap();
    assert!(fixtures.len() > 20);
    for fixture in fixtures {
        let name = fixture.name;
        let decoded = decode(fixture.bytes, &fixture.pcm)
            .unwrap_or_else(|error| panic!("{name}: probe failed: {error}"));
        assert!(
            decoded.stopped_by.is_none(),
            "{name}: {:?}",
            decoded.stopped_by
        );
        assert_eq!(decoded.sample_rate, Some(fixture.pcm.sample_rate), "{name}");
        assert_eq!(
            decoded.channels,
            Some(usize::from(fixture.pcm.channels)),
            "{name}"
        );
        assert_ne!(decoded.verified, Some(false), "{name}: checksum mismatch");
        assert_eq!(
            decoded.samples.count(),
            fixture.pcm.samples.count(),
            "{name}"
        );
        assert!(
            same_samples(&decoded.samples, &fixture.pcm.samples),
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
        let decoded = decode(fixture.bytes, &fixture.pcm).unwrap();
        assert_eq!(
            decoded.claimed_frames,
            Some(claimed_frames as u64),
            "{}",
            fixture.name
        );
        assert!(
            same_samples(&decoded.samples, &fixture.pcm.samples),
            "{}",
            fixture.name
        );
    }
}

#[test]
fn truncated_fixtures_decode_a_strict_prefix() {
    let fixtures = fixtures_of(|kind| kind == Kind::Truncated).unwrap();
    assert!(fixtures.len() >= 2);
    for fixture in fixtures {
        let name = fixture.name;
        let decoded = decode(fixture.bytes, &fixture.pcm).unwrap();
        assert_eq!(
            decoded.claimed_frames,
            Some(fixture.pcm.frames() as u64),
            "{name}"
        );
        assert!(
            decoded.samples.count() < fixture.pcm.samples.count(),
            "{name}: not short"
        );
        assert!(decoded.samples.count() > 0, "{name}: nothing decoded");
        assert!(
            is_prefix(&decoded.samples, &fixture.pcm.samples),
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
        assert!(
            decode(fixture.bytes, &fixture.pcm).is_err(),
            "{}",
            fixture.name
        );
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
        let bytes = std::fs::read(&path).unwrap();
        let placeholder = Pcm {
            sample_rate: 0,
            channels: 1,
            samples: Samples::Int {
                bits: 32,
                values: Vec::new(),
            },
        };
        let decoded = decode(bytes, &placeholder).unwrap();
        assert!(
            decoded.stopped_by.is_none(),
            "{name}: {:?}",
            decoded.stopped_by
        );
        assert_ne!(decoded.verified, Some(false), "{name}: checksum mismatch");
        let channels = decoded.channels.unwrap();
        let frames = decoded.samples.count() / channels;
        assert_eq!(decoded.claimed_frames, Some(frames as u64), "{name}");
        let seconds =
            f64::from(u32::try_from(frames).unwrap()) / f64::from(decoded.sample_rate.unwrap());
        assert!((10.0..=20.0).contains(&seconds), "{name}: {seconds:.2} s");
    }
}
