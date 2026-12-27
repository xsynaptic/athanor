//! The real binary against the toolbox's pinned tools; `cargo xtask test-full` runs these, and they are ignored elsewhere

use std::env;
use std::ffi::{OsStr, OsString};
use std::fmt::Write as _;
use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::thread;

use assert_cmd::cargo::cargo_bin_cmd;
use athanor::measure::loudness::{Meter, Reading};
use athanor::{policy, probe};
use fixture_gen::ebu::{self, Expected};
use fixture_gen::{BeatPattern, Kind, Samples, Signal};
use lofty::file::TaggedFileExt;
use lofty::tag::{Accessor, ItemKey};
use serde_json::{Value, json};

const MANIFEST: &str = "manifest.json";
const WORKERS: usize = 4;
// The base's rate, so the true-peak cases reach the meter without a resample
const EBU_RATE: u32 = 44_100;
const LOUDNESS_TOLERANCE_LU: f64 = 0.1;
const SAMPLE_PEAK_TOLERANCE_DB: f64 = 0.1;
const HEADROOM_DB: f64 = 0.1;
const BPM_TOLERANCE: f64 = 0.01;
const DRIFT_TOLERANCE_BPM: f64 = 0.1;
// 48 kHz over 44.1 kHz
const STREAM_RATIO: (u64, u64) = (160, 147);
// ffmpeg 8.1's muxer pads short when a length falls 1 to 46 frames past a multiple of 1152
const MP3_LENGTHS: [usize; 5] = [44_927, 44_928, 44_929, 44_974, 44_975];
const ANALYSES: &str = "waveform,fingerprint,bpm,key";
const COVER: &[u8] = &[
    0xff, 0xd8, 0xff, 0xe0, 0, 0x10, b'J', b'F', b'I', b'F', 0, 0xff, 0xd9,
];

fn scratch(name: &str) -> PathBuf {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("pipeline")
        .join(name);
    if directory.exists() {
        fs::remove_dir_all(&directory).unwrap();
    }
    fs::create_dir_all(&directory).unwrap();
    directory
}

#[expect(
    clippy::disallowed_methods,
    reason = "The binary reads paths, so uploads, jobs and covers go to scratch files as a caller writes them"
)]
fn write(directory: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = directory.join(name);
    fs::write(&path, bytes).unwrap();
    path
}

fn schemas() -> &'static Value {
    static SCHEMAS: OnceLock<Value> = OnceLock::new();
    SCHEMAS.get_or_init(|| {
        let output = cargo_bin_cmd!("athanor").arg("schema").output().unwrap();
        assert!(output.status.success());
        serde_json::from_slice(&output.stdout).unwrap()
    })
}

fn recipes() -> Value {
    let output = cargo_bin_cmd!("athanor").arg("recipes").output().unwrap();
    assert!(output.status.success());
    let recipes = serde_json::from_slice(&output.stdout).unwrap();
    assert_valid("recipes", &recipes);
    recipes
}

fn assert_valid(contract: &str, instance: &Value) {
    let validator = jsonschema::validator_for(&schemas()[contract]).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .map(|error| format!("{} at {}", error, error.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{contract}: {errors:#?}");
}

// Every manifest the suite reads is checked against the schema callers validate with
fn run(contract: &str, args: &[&OsStr], out: &Path) -> Value {
    let output = cargo_bin_cmd!("athanor")
        .arg(contract)
        .args(args)
        .arg("--out")
        .arg(out)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{contract} {args:?}: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let manifest: Value = serde_json::from_slice(&fs::read(out.join(MANIFEST)).unwrap()).unwrap();
    assert_valid(contract, &manifest);
    manifest
}

fn ingest(upload: &Path, out: &Path) -> Value {
    let args = [upload.as_os_str(), "--analyses".as_ref(), ANALYSES.as_ref()];
    run("ingest", &args, out)
}

type Queue<Item> = Mutex<std::iter::Enumerate<std::vec::IntoIter<Item>>>;

fn in_parallel<Item: Send, Output: Send>(
    items: Vec<Item>,
    work: impl Fn(Item) -> Output + Sync,
) -> Vec<Output> {
    let queue = Mutex::new(items.into_iter().enumerate());
    let done = Mutex::new(Vec::new());
    thread::scope(|scope| {
        for _ in 0..WORKERS {
            scope.spawn(|| drain(&queue, &work, &done));
        }
    });
    let mut done = done.into_inner().unwrap();
    done.sort_by_key(|(index, _)| *index);
    done.into_iter().map(|(_, output)| output).collect()
}

fn drain<Item, Output>(
    queue: &Queue<Item>,
    work: &impl Fn(Item) -> Output,
    done: &Mutex<Vec<(usize, Output)>>,
) {
    loop {
        let next = queue.lock().unwrap().next();
        let Some((index, item)) = next else {
            return;
        };
        let output = work(item);
        done.lock().unwrap().push((index, output));
    }
}

struct Ingested {
    name: String,
    out: PathBuf,
    manifest: Value,
    again: Value,
}

fn true_peak_cases() -> Vec<(ebu::Case, f64)> {
    ebu::tech_3341()
        .into_iter()
        .filter_map(|case| match case.expected {
            Expected::TruePeak { dbtp } => Some((case, dbtp)),
            Expected::Loudness { .. } | Expected::LoudnessRange { .. } => None,
        })
        .collect()
}

fn ebu_name(case: &ebu::Case) -> String {
    format!("ebu-{}.wav", case.id)
}

// Every accepted catalogue fixture and the true-peak cases, each ingested twice
fn ingested() -> &'static [Ingested] {
    static INGESTED: OnceLock<Vec<Ingested>> = OnceLock::new();
    INGESTED.get_or_init(|| {
        let mut uploads: Vec<(String, Vec<u8>)> = fixture_gen::entries()
            .filter(|(_, kind)| {
                matches!(kind, Kind::Valid | Kind::ShortTail { accepted: true, .. })
            })
            .map(|(name, _)| (name.to_owned(), fixture_gen::build(name).unwrap().bytes))
            .collect();
        for (case, _) in true_peak_cases() {
            let bytes = fixture_gen::wav_f32(&case.signal(EBU_RATE).unwrap()).unwrap();
            uploads.push((ebu_name(&case), bytes));
        }
        in_parallel(uploads, |(name, bytes)| {
            let directory = scratch(&name);
            let upload = write(&directory, &name, &bytes);
            let out = directory.join("out");
            let manifest = ingest(&upload, &out);
            let again = ingest(&upload, &directory.join("again"));
            Ingested {
                name,
                out,
                manifest,
                again,
            }
        })
    })
}

fn sha256(file: &Value) -> &str {
    file["sha256"].as_str().unwrap()
}

fn reading(value: &Value) -> Reading {
    serde_json::from_value(value.clone()).unwrap()
}

fn assert_near(label: &str, measured: Reading, expected: Reading, tolerance: f64) {
    match (measured.value(), expected.value()) {
        (Some(measured), Some(expected)) => assert!(
            (measured - expected).abs() <= tolerance,
            "{label}: measured {measured:.3}, expected {expected:.3} ± {tolerance}"
        ),
        (None, None) => {}
        (measured, expected) => panic!("{label}: measured {measured:?}, expected {expected:?}"),
    }
}

fn frames(path: &Path) -> u64 {
    probe::probe(path, &policy::DEFAULT)
        .unwrap()
        .report
        .decoded_frames
}

fn pcm_sha256(path: &Path) -> String {
    probe::probe(path, &policy::DEFAULT)
        .unwrap()
        .report
        .pcm_sha256
        .unwrap()
}

// A moved hash under an unchanged recipe means a revision is due; accept a new snapshot only for an intended move
// One table for arm64 and amd64, since the base's ffmpeg runs without SIMD; the stream and MP3 differ per host
#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn bases_and_measure_files_keep_their_committed_bytes() {
    let mut table = String::new();
    let derived = in_parallel(ingested().iter().collect(), |ingested: &Ingested| {
        let directory = ingested.out.with_file_name("downloads");
        let cover = write(ingested.out.parent().unwrap(), "cover.jpg", COVER);
        let (manifest, _) = derive(
            &ingested.out.join("base.flac"),
            &tagged_job(&ingested.manifest, &cover),
            &directory,
        );
        manifest
    });
    let mut recipes = Vec::new();
    for (ingested, derived) in ingested().iter().zip(&derived) {
        let name = &ingested.name;
        let base = sha256(&ingested.manifest["base"]["file"]);
        assert_eq!(
            base,
            sha256(&ingested.again["base"]["file"]),
            "{name}: base differs on a second run"
        );
        let waveform = &ingested.manifest["measurements"]["waveform"];
        let renditions = derived["renditions"].as_array().unwrap();
        let [flac, aiff] = [0, 1].map(|index| &renditions[index]);
        let row_recipes = [
            ("base", &ingested.manifest["base"]["recipe"]),
            ("waveform", &waveform["recipe"]),
            ("flac", &flac["recipe"]),
            ("aiff", &aiff["recipe"]),
        ]
        .map(|(output, recipe)| format!("{output} {}", recipe.as_str().unwrap()));
        if recipes.is_empty() {
            recipes = row_recipes.to_vec();
        }
        assert_eq!(recipes, row_recipes, "{name}: recipes differ between runs");
        writeln!(
            table,
            "{name}\n  base     {base}\n  waveform {}\n  flac     {}\n  aiff     {}",
            sha256(&waveform["file"]),
            sha256(&flac["file"]),
            sha256(&aiff["file"])
        )
        .unwrap();
    }
    let table = format!("recipes: {}\n\n{table}", recipes.join(", "));
    insta::assert_snapshot!("hashes", table);
}

// `FORMAT.md`: a fourth-order Linkwitz-Riley crossover, each band 6 dB down at its edge, matched within one level
#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn waveform_bands_split_at_the_spec_s_edges() {
    const IN_BAND: f64 = -9.01;
    const AT_EDGE: f64 = IN_BAND - 6.02;
    let tones: [(f64, [Option<f64>; 3]); 5] = [
        (50.0, [Some(IN_BAND), None, None]),
        (200.0, [Some(AT_EDGE), Some(AT_EDGE), None]),
        (600.0, [None, Some(IN_BAND), None]),
        (2_000.0, [None, Some(AT_EDGE), Some(AT_EDGE)]),
        (8_000.0, [None, None, Some(IN_BAND)]),
    ];
    let level = |decibels: f64| 255.0 * (1.0 + decibels / 60.0);
    let medians = in_parallel(tones.to_vec(), |(frequency, expected)| {
        let name = format!("tone-{frequency}.wav");
        let directory = scratch(&name);
        let signal = Signal::sine(EBU_RATE, 88_200, &[frequency, frequency], -6.0);
        let bytes = fixture_gen::wav_s16(&signal).unwrap();
        let manifest = ingest(&write(&directory, &name, &bytes), &directory.join("out"));
        let medians = manifest["measurements"]["waveform"]["bands"]["medians"].clone();
        (frequency, expected, medians)
    });
    for (frequency, expected, medians) in medians {
        for (band, expected) in expected.into_iter().enumerate() {
            let median = medians[band].as_f64().unwrap();
            match expected {
                Some(decibels) => assert!(
                    (median - level(decibels)).abs() <= 1.5,
                    "{frequency} Hz, band {band}: {median}, expected {:.1}",
                    level(decibels)
                ),
                None => assert!(
                    median < level(IN_BAND - 30.0),
                    "{frequency} Hz, band {band}: {median} is not 30 dB down"
                ),
            }
        }
    }
}

// The size check ahead of the encode counts on this layout
#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn an_untagged_aiff_is_54_bytes_and_the_base_s_samples() {
    let ingested = ingested()
        .iter()
        .find(|ingested| ingested.name == "flac-s16.flac")
        .unwrap();
    let base = ingested.out.join("base.flac");
    let job = json!({
        "base_sha256": ingested.manifest["base"]["file"]["sha256"],
        "renditions": [{ "rendition": "aiff" }],
    });
    let (derived, _) = derive(&base, &job, &ingested.out.with_file_name("untagged-aiff"));
    let aiff = only_rendition(&derived, "aiff");
    assert_eq!(aiff["file"]["bytes"], 54 + frames(&base) * 2 * 2);
}

fn interleaved(samples: &Samples) -> Vec<f64> {
    match samples {
        Samples::Int { bits, values } => {
            let full_scale = f64::from(1_u32 << (bits - 1));
            values
                .iter()
                .map(|value| f64::from(*value) / full_scale)
                .collect()
        }
        Samples::F32(values) => values.iter().map(|value| f64::from(*value)).collect(),
        Samples::F64(values) => values.clone(),
    }
}

// The expectation is the meter over the fixture's own samples, so the base, its decode and the wiring are what is checked
#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn loudness_and_sample_peak_follow_each_signal() {
    let mut checked = 0;
    for ingested in ingested() {
        let Ok(fixture) = fixture_gen::build(&ingested.name) else {
            continue;
        };
        let mut meter =
            Meter::new(usize::from(fixture.pcm.channels), fixture.pcm.sample_rate).unwrap();
        meter.add(&interleaved(&fixture.pcm.samples)).unwrap();
        let loudness = &ingested.manifest["measurements"]["loudness"];
        let name = &ingested.name;
        let gain = ingested.manifest["base"]["gain_db"].as_f64();
        let sample_peak = match gain {
            Some(_) => Reading::Value {
                value: -HEADROOM_DB,
            },
            None => meter.sample_peak(),
        };
        let integrated = match meter.integrated() {
            Reading::Value { value } => Reading::Value {
                value: value + gain.unwrap_or(0.0),
            },
            absent @ Reading::Absent { .. } => absent,
        };
        assert_near(
            &format!("{name} integrated"),
            reading(&loudness["integrated_lufs"]),
            integrated,
            LOUDNESS_TOLERANCE_LU,
        );
        assert_near(
            &format!("{name} sample peak"),
            reading(&loudness["sample_peak_dbfs"]),
            sample_peak,
            SAMPLE_PEAK_TOLERANCE_DB,
        );
        checked += 1;
    }
    assert!(checked > 20, "{checked} fixtures checked");
}

// The base's gain moves the true peak by exactly its amount
#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn true_peak_meets_tech_3341_cases_15_to_23() {
    let cases = true_peak_cases();
    assert_eq!(cases.len(), 9);
    for (case, dbtp) in cases {
        let name = ebu_name(&case);
        let ingested = ingested()
            .iter()
            .find(|ingested| ingested.name == name)
            .unwrap();
        let gain = ingested.manifest["base"]["gain_db"].as_f64().unwrap_or(0.0);
        let expected = dbtp + gain;
        let measured = reading(&ingested.manifest["measurements"]["loudness"]["true_peak_dbtp"])
            .value()
            .unwrap();
        assert!(
            (expected - ebu::TRUE_PEAK_BELOW_DB..=expected + ebu::TRUE_PEAK_ABOVE_DB)
                .contains(&measured),
            "{name}: measured {measured:.3} dBTP, expected {expected:.3} (+{}/-{})",
            ebu::TRUE_PEAK_ABOVE_DB,
            ebu::TRUE_PEAK_BELOW_DB
        );
    }
}

#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn the_gain_is_cut_only_when_a_peak_passes_full_scale() {
    let over = ["wav-f32-over.wav", "wav-f32-over-48k.wav"];
    let mut cut = Vec::new();
    for ingested in ingested() {
        let name = ingested.name.as_str();
        let base = &ingested.manifest["base"];
        let warned = codes(&ingested.manifest).contains(&"gain_reduced");
        assert_eq!(warned, base["gain_db"].is_number(), "{name}");
        let Some(gain) = base["gain_db"].as_f64() else {
            continue;
        };
        if over.contains(&name) {
            assert!((gain + 3.1).abs() < 0.01, "{name}: {gain} dB");
        }
        assert!(gain < -HEADROOM_DB, "{name}: {gain} dB");
        cut.push(name);
    }
    assert_eq!(cut, [over[0], over[1], "wav-s16-hot-48k.wav"]);
}

fn codes(manifest: &Value) -> Vec<&str> {
    manifest["warnings"]
        .as_array()
        .unwrap()
        .iter()
        .map(|warning| warning["code"].as_str().unwrap())
        .collect()
}

#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn a_claimed_depth_passes_through_only_when_the_samples_keep_to_it() {
    let signal = Signal::sine(EBU_RATE, 44_100, &[997.0, 1499.0], -3.0);
    for (name, stored, container) in [
        ("clean-24.wav", 16, 24),
        ("clean-32.wav", 16, 32),
        ("dirty-24.wav", 24, 24),
        ("dirty-32.wav", 32, 32),
    ] {
        let directory = scratch(name);
        let bytes = fixture_gen::wav_claiming_16_bits(&signal, stored, container).unwrap();
        let upload = write(&directory, name, &bytes);
        let manifest = ingest(&upload, &directory.join("out"));
        let clean = stored == 16;
        assert_eq!(manifest["base"]["passthrough"], clean, "{name}");
        assert_eq!(manifest["original_redundant"], clean, "{name}");
        let reduced = manifest["warnings"]
            .as_array()
            .unwrap()
            .iter()
            .find(|warning| warning["code"] == "resolution_reduced")
            .map(|warning| warning["detail"].as_str().unwrap());
        let expected = "over 16-bit 44100 Hz to 16-bit 44100 Hz";
        assert_eq!(reduced, (!clean).then_some(expected), "{name}");
    }
}

#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn a_float_file_of_unscaled_integers_makes_a_base_at_full_scale() {
    for rate in [44_100, 48_000] {
        let name = format!("unscaled-{rate}.wav");
        let directory = scratch(&name);
        let mut signal = Signal::sine(rate, 44_100, &[997.0, 1499.0], 0.0);
        for value in &mut signal.values {
            *value *= 2_147_483_648.0;
        }
        let upload = write(&directory, &name, &fixture_gen::wav_f64(&signal).unwrap());
        let manifest = ingest(&upload, &directory.join("out"));
        let peak = &manifest["measurements"]["loudness"]["sample_peak_dbfs"];
        let expected = Reading::Value {
            value: -HEADROOM_DB,
        };
        assert_near(&name, reading(peak), expected, SAMPLE_PEAK_TOLERANCE_DB);
    }
}

#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn a_few_frames_make_a_base_or_are_refused_as_empty() {
    for (rate, frames, accepted) in [
        (44_100, 1, true),
        (44_100, 32, true),
        (48_000, 1, true),
        (88_200, 1, true),
        (88_201, 1, false),
        (96_000, 1, false),
        (96_000, 2, true),
        (192_000, 1, false),
        (192_000, 2, false),
        (192_000, 3, true),
    ] {
        let name = format!("frames-{rate}-{frames}.wav");
        let directory = scratch(&name);
        let signal = Signal::sine(rate, frames, &[997.0, 1499.0], -3.0);
        let upload = write(&directory, &name, &fixture_gen::wav_s16(&signal).unwrap());
        let out = directory.join("out");
        if accepted {
            let manifest = ingest(&upload, &out);
            let fingerprint = &manifest["measurements"]["fingerprint"];
            assert_eq!(fingerprint["reason"], "too_short", "{name}");
            continue;
        }
        cargo_bin_cmd!("athanor")
            .arg("ingest")
            .arg(&upload)
            .arg("--out")
            .arg(&out)
            .assert()
            .code(65);
        let manifest: Value =
            serde_json::from_slice(&fs::read(out.join(MANIFEST)).unwrap()).unwrap();
        assert_eq!(manifest["refusal"]["code"], "empty", "{name}");
    }
}

fn stream_job(ingest: &Value, tags: &Value) -> Value {
    stream_job_at(160, ingest, tags)
}

fn stream_job_at(bitrate_kbps: u32, ingest: &Value, tags: &Value) -> Value {
    let job = json!({
        "base_sha256": ingest["base"]["file"]["sha256"],
        "renditions": [{ "rendition": "stream", "bitrate_kbps": bitrate_kbps }],
        "tags": tags,
    });
    assert_valid("derive_job", &job);
    job
}

fn only_rendition<'manifest>(derived: &'manifest Value, rendition: &str) -> &'manifest Value {
    let made = derived["renditions"].as_array().unwrap();
    assert_eq!(made.len(), 1, "{derived}");
    assert_eq!(made[0]["rendition"], rendition);
    &made[0]
}

#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn the_stream_follows_the_base_length_and_reproduces() {
    let (numerator, denominator) = STREAM_RATIO;
    let streamed = in_parallel(ingested().iter().collect(), |ingested: &Ingested| {
        let base = ingested.out.join("base.flac");
        let job = stream_job(&ingested.manifest, &json!({}));
        let directory = ingested.out.with_file_name("streams");
        fs::create_dir_all(&directory).unwrap();
        let (first, _) = derive(&base, &job, &directory.join("first"));
        let (second, _) = derive(&base, &job, &directory.join("second"));
        (ingested, first, second)
    });
    for (ingested, first, second) in streamed {
        let name = &ingested.name;
        let base_frames = frames(&ingested.out.join("base.flac"));
        let nearest = (2 * base_frames * numerator + denominator) / (2 * denominator);
        let stream = only_rendition(&first, "stream");
        assert_eq!(stream["valid_frames"], nearest, "{name}: stream length");
        assert_eq!(
            sha256(&stream["file"]),
            sha256(&only_rendition(&second, "stream")["file"]),
            "{name}: stream differs on a second run"
        );
    }
}

#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn the_stream_is_made_at_the_bitrate_the_job_names() {
    let ingested = ingested()
        .iter()
        .find(|ingested| ingested.name == "flac-s16.flac")
        .unwrap();
    let base = ingested.out.join("base.flac");
    let mut bytes = Vec::new();
    for bitrate in [128, 160] {
        let job = stream_job_at(bitrate, &ingested.manifest, &json!({}));
        let directory = ingested.out.with_file_name(format!("stream-{bitrate}"));
        let (derived, _) = derive(&base, &job, &directory);
        let stream = only_rendition(&derived, "stream");
        assert_eq!(stream["bitrate_kbps"], bitrate);
        assert_eq!(derived["policy"]["stream"]["bitrate_kbps"], bitrate);
        assert_eq!(
            stream["recipe"],
            recipes()["stream"][bitrate.to_string()],
            "{bitrate}"
        );
        bytes.push(stream["file"]["bytes"].as_u64().unwrap());
    }
    assert!(bytes[0] < bytes[1], "{bytes:?}");
}

// The muxer writes the tags, so this checks they change neither the edit list nor what a decoder hands over
#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn a_tagged_stream_decodes_as_an_untagged_one_and_names_itself() {
    let directory = scratch("stream-tags");
    let name = "flac-s16.flac";
    let upload = write(&directory, name, &fixture_gen::build(name).unwrap().bytes);
    let ingested = ingest(&upload, &directory.join("ingest"));
    let base = directory.join("ingest/base.flac");
    let tags = json!({
        "title": "Ünïcödé Title",
        "artist": "Fixture Artist",
        "album_artist": "Various Artists",
        "album": "Fixture Album",
        "track_number": 3,
        "track_total": 9,
        "disc_number": 1,
        "disc_total": 2,
        "date": "2012",
    });
    let (untagged, _) = derive(
        &base,
        &stream_job(&ingested, &json!({})),
        &directory.join("untagged"),
    );
    let (tagged, out) = derive(
        &base,
        &stream_job(&ingested, &tags),
        &directory.join("tagged"),
    );
    let untagged = only_rendition(&untagged, "stream");
    let tagged = only_rendition(&tagged, "stream");
    for field in ["valid_frames", "encoder_delay", "input_frames"] {
        assert_eq!(tagged[field], untagged[field], "{field}");
    }
    assert_eq!(
        tagged["decoded"]["raw_frames"],
        untagged["decoded"]["raw_frames"]
    );
    assert_eq!(tagged["container"]["faststart"], true);
    assert_ne!(sha256(&tagged["file"]), sha256(&untagged["file"]));

    let file = lofty::read_from_path(out.join("stream.mp4")).unwrap();
    let tag = file.primary_tag().unwrap();
    assert_eq!(tag.title().as_deref(), Some("Ünïcödé Title"));
    assert_eq!(tag.artist().as_deref(), Some("Fixture Artist"));
    assert_eq!(
        tag.get_string(ItemKey::AlbumArtist),
        Some("Various Artists")
    );
    assert_eq!(tag.album().as_deref(), Some("Fixture Album"));
    assert_eq!((tag.track(), tag.track_total()), (Some(3), Some(9)));
    assert_eq!((tag.disk(), tag.disk_total()), (Some(1), Some(2)));
    assert_eq!(tag.get_string(ItemKey::RecordingDate), Some("2012"));
}

// The sample count is read from ffmpeg's log, which cuts both titles at 255 bytes, inside a character
#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn a_long_non_ascii_title_makes_a_stream() {
    let directory = scratch("stream-long-title");
    let name = "flac-s16.flac";
    let upload = write(&directory, name, &fixture_gen::build(name).unwrap().bytes);
    let ingested = ingest(&upload, &directory.join("ingest"));
    for (run, title) in [
        ("two-byte", "é".repeat(140)),
        ("three-byte", format!("a{}", "日本".repeat(50))),
    ] {
        let (derived, out) = derive(
            &directory.join("ingest/base.flac"),
            &stream_job(&ingested, &json!({ "title": title })),
            &directory.join(run),
        );
        only_rendition(&derived, "stream");
        let file = lofty::read_from_path(out.join("stream.mp4")).unwrap();
        let tag = file.primary_tag().unwrap();
        assert_eq!(tag.title().as_deref(), Some(title.as_str()));
    }
}

fn marking_analyzers(directory: &Path, marks: &Path) {
    fs::create_dir_all(directory).unwrap();
    for name in ["fpcalc", "qm-beats", "keydetect"] {
        let mark = marks.join(name);
        let script = format!(
            "#!/bin/sh\n: > '{}'\nPATH=\"${{PATH#*:}}\"\nexec {name} \"$@\"\n",
            mark.display()
        );
        let path = write(directory, name, script.as_bytes());
        fs::set_permissions(&path, fs::Permissions::from_mode(0o755)).unwrap();
    }
}

fn names_in(directory: &Path) -> Vec<String> {
    let mut names: Vec<String> = fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    names.sort();
    names
}

fn keys(object: &Value) -> Vec<&str> {
    object
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect()
}

#[expect(
    clippy::disallowed_methods,
    reason = "The binary finds the analyzers on PATH, which the marking scripts lead"
)]
#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn an_ingest_spawns_and_reports_only_the_analyses_it_was_asked_for() {
    const ALWAYS: [&str; 4] = ["clipping", "loudness", "pcm_sha256", "seconds"];
    let cases: [(&str, &[&str], &[&str]); 7] = [
        ("", &[], &["decode", "total"]),
        ("waveform", &[], &["decode", "total"]),
        (
            "fingerprint",
            &["fpcalc"],
            &["decode", "fingerprint", "total"],
        ),
        ("bpm", &["qm-beats"], &["bpm_key", "decode", "total"]),
        ("key", &["keydetect"], &["bpm_key", "decode", "total"]),
        (
            "key,bpm",
            &["keydetect", "qm-beats"],
            &["bpm_key", "decode", "total"],
        ),
        (
            ANALYSES,
            &["fpcalc", "keydetect", "qm-beats"],
            &["bpm_key", "decode", "fingerprint", "total"],
        ),
    ];
    let name = "wav-s24.wav";
    let directory = scratch("analyses");
    let upload = write(&directory, name, &fixture_gen::build(name).unwrap().bytes);
    let mut loudness: Option<Value> = None;
    for (analyses, spawned, timed) in cases {
        let run = directory.join(format!("run-{analyses}"));
        let (out, marks, bin) = (run.join("out"), run.join("marks"), run.join("bin"));
        fs::create_dir_all(&marks).unwrap();
        marking_analyzers(&bin, &marks);
        let mut path = OsString::from(&bin);
        path.push(":");
        path.push(env::var_os("PATH").unwrap());
        let mut command = cargo_bin_cmd!("athanor");
        command.arg("ingest").arg(&upload).env("PATH", path);
        if !analyses.is_empty() {
            command.arg("--analyses").arg(analyses);
        }
        command.arg("--out").arg(&out).assert().code(0);
        assert_eq!(names_in(&marks), spawned, "{analyses:?}: analyzers spawned");

        let manifest: Value =
            serde_json::from_slice(&fs::read(out.join(MANIFEST)).unwrap()).unwrap();
        assert_valid("ingest", &manifest);
        let measurements = &manifest["measurements"];
        let mut expected: Vec<&str> = ALWAYS.to_vec();
        expected.extend(analyses.split(',').filter(|analysis| !analysis.is_empty()));
        expected.sort_unstable();
        assert_eq!(keys(measurements), expected, "{analyses:?}: measurements");
        assert_eq!(
            keys(&measurements["seconds"]),
            timed,
            "{analyses:?}: timings"
        );
        let mut files = vec!["base.flac", MANIFEST];
        if analyses.contains("waveform") {
            files.push("waveform.wavedata");
        }
        assert_eq!(names_in(&out), files, "{analyses:?}: what ingest left");
        // The true peak runs in another filter graph without the bands, and must read the same
        let first = loudness.get_or_insert_with(|| measurements["loudness"].clone());
        assert_eq!(&measurements["loudness"], first, "{analyses:?}: loudness");
    }
}

fn fold(bpm: f64, range: &Value) -> f64 {
    let low = range[0].as_f64().unwrap();
    let high = range[1].as_f64().unwrap();
    let mut folded = bpm;
    while folded < low {
        folded *= 2.0;
    }
    while folded >= high {
        folded /= 2.0;
    }
    folded
}

#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn bpm_reads_the_synthetic_beat_patterns() {
    let readings = in_parallel(fixture_gen::beat_patterns(), |pattern: BeatPattern| {
        let name = format!("{}.wav", pattern.name);
        let directory = scratch(&name);
        let bytes = fixture_gen::wav_s16(&pattern.signal(EBU_RATE)).unwrap();
        let manifest = ingest(&write(&directory, &name, &bytes), &directory.join("out"));
        (pattern, manifest["measurements"]["bpm"].clone())
    });
    assert_eq!(readings.len(), 10);
    for (pattern, bpm) in readings {
        let name = &pattern.name;
        assert_eq!(bpm["state"], "value", "{name}: {bpm}");
        let drift = pattern.end_bpm - pattern.start_bpm;
        if drift == 0.0 {
            let expected = fold(pattern.mean_bpm(), &bpm["fold_range_bpm"]);
            let measured = bpm["bpm"].as_f64().unwrap();
            assert!(
                (measured - expected).abs() <= BPM_TOLERANCE,
                "{name}: {measured} BPM, expected {expected}"
            );
            continue;
        }
        let measured = bpm["stability"]["drift_bpm"].as_f64().unwrap();
        assert!(
            (measured - drift).abs() <= DRIFT_TOLERANCE_BPM,
            "{name}: drift {measured}, expected {drift:+}"
        );
    }
}

fn job(ingest: &Value, renditions: &Value, album: Option<&Value>, cover: &Path) -> Value {
    let readings = |loudness: &Value| {
        json!({
            "integrated_lufs": loudness["integrated_lufs"],
            "true_peak_dbtp": loudness["true_peak_dbtp"],
        })
    };
    let job = json!({
        "base_sha256": ingest["base"]["file"]["sha256"],
        "renditions": renditions,
        "tags": {
            "title": "Pipeline",
            "artist": "Fixture Artist",
            "album": "Fixture Album",
            "track_number": 3,
            "track_total": 9,
            "date": "2012-05-01",
        },
        "track_loudness": readings(&ingest["measurements"]["loudness"]),
        "album_loudness": album.map(readings),
        "cover": { "path": cover, "width": 1, "height": 1 },
    });
    assert_valid("derive_job", &job);
    job
}

// Every field, so the table pins each tag layout; no loudness, since its last digits may differ per host
fn tagged_job(ingest: &Value, cover: &Path) -> Value {
    let job = json!({
        "base_sha256": ingest["base"]["file"]["sha256"],
        "renditions": [{ "rendition": "aiff" }, { "rendition": "flac" }],
        "tags": {
            "title": "Ünïcödé Title",
            "artist": "Fixture Artist",
            "album_artist": "Various Artists",
            "album": "Fixture Album",
            "track_number": 3,
            "track_total": 9,
            "disc_number": 1,
            "disc_total": 2,
            "date": "2012-05-01",
            "genre": "Psytrance",
            "label": "Fixture Label",
            "catalog_number": "CAT001",
            "bpm": 145.5,
            "compilation": true,
            "isrc": "XX0000000001",
            "url": "https://example.com/release",
            "comment": "Fixture comment",
        },
        "cover": { "path": cover, "width": 1, "height": 1 },
    });
    assert_valid("derive_job", &job);
    job
}

fn derive(base: &Path, job: &Value, out: &Path) -> (Value, PathBuf) {
    let job_path = out.with_extension("json");
    fs::create_dir_all(out.parent().unwrap()).unwrap();
    write(
        out.parent().unwrap(),
        job_path.file_name().unwrap().to_str().unwrap(),
        &serde_json::to_vec(job).unwrap(),
    );
    let output = cargo_bin_cmd!("athanor")
        .arg("derive")
        .arg(base)
        .arg("--job")
        .arg(&job_path)
        .arg("--out")
        .arg(out)
        .output()
        .unwrap();
    assert_eq!(
        output.status.code(),
        Some(0),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let manifest: Value = serde_json::from_slice(&fs::read(out.join(MANIFEST)).unwrap()).unwrap();
    assert_valid("derive", &manifest);
    let mut expected: Vec<String> = manifest["renditions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|made| made["file"]["name"].as_str().unwrap().to_owned())
        .chain([MANIFEST.to_owned()])
        .collect();
    expected.sort();
    assert_eq!(
        names_in(out),
        expected,
        "{}: what derive left in --out",
        out.display()
    );
    (manifest, out.to_path_buf())
}

#[expect(
    clippy::disallowed_methods,
    reason = "Symphonia here reads no MP3, so the toolbox's ffmpeg decodes it as a player would, honouring the LAME tag"
)]
fn mp3_frames(path: &Path, channels: u64) -> u64 {
    let output = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i"])
        .arg(path)
        .args(["-f", "s16le", "pipe:1"])
        .output()
        .unwrap();
    assert!(output.status.success());
    output.stdout.len() as u64 / (2 * channels)
}

#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn the_mp3_decodes_to_the_base_length_on_each_side_of_a_frame_boundary() {
    let decoded = in_parallel(MP3_LENGTHS.to_vec(), |length| {
        let name = format!("mp3-{length}");
        let directory = scratch(&name);
        let signal = Signal::sine(EBU_RATE, length, &[997.0, 1499.0], -3.0);
        let upload = write(
            &directory,
            "upload.wav",
            &fixture_gen::wav_s16(&signal).unwrap(),
        );
        let manifest = ingest(&upload, &directory.join("out"));
        let base = directory.join("out/base.flac");
        let cover = write(&directory, "cover.jpg", COVER);
        let (_, derived) = derive(
            &base,
            &job(&manifest, &json!([{ "rendition": "mp3" }]), None, &cover),
            &directory.join("derived"),
        );
        (
            length,
            frames(&base),
            mp3_frames(&derived.join("download.mp3"), 2),
        )
    });
    for (length, base, mp3) in decoded {
        assert_eq!(base, length as u64, "{length}: base length");
        assert_eq!(mp3, base, "{length}: MP3 length");
    }
}

#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn one_upload_runs_through_ingest_album_and_derive() {
    let name = "flac-s24-96k.flac";
    let directory = scratch("end-to-end");
    let upload = write(&directory, name, &fixture_gen::build(name).unwrap().bytes);
    let ingest_out = directory.join("ingest");
    let ingested = ingest(&upload, &ingest_out);
    let album = run(
        "album",
        &[ingest_out.join(MANIFEST).as_os_str()],
        &directory.join("album"),
    );
    let cover = write(&directory, "cover.jpg", COVER);
    let base = ingest_out.join("base.flac");
    let (derived, out) = derive(
        &base,
        &job(
            &ingested,
            &json!([
                { "rendition": "mp3" },
                { "rendition": "stream", "bitrate_kbps": 160 },
                { "rendition": "aiff" },
                { "rendition": "flac" },
            ]),
            Some(&album["album"]),
            &cover,
        ),
        &directory.join("derived"),
    );
    let made: Vec<&Value> = derived["renditions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|made| &made["rendition"])
        .collect();
    assert_eq!(made, ["stream", "flac", "aiff", "mp3"]);
    let recipes = recipes();
    assert_eq!(ingested["base"]["recipe"], recipes["base"]);
    for output in ["waveform", "fingerprint"] {
        assert_eq!(
            ingested["measurements"][output]["recipe"], recipes[output],
            "{output}"
        );
    }
    for made in &derived["renditions"].as_array().unwrap()[1..] {
        let output = made["rendition"].as_str().unwrap();
        assert_eq!(made["recipe"], recipes[output], "{output}");
    }

    let album_lufs = reading(&album["album"]["integrated_lufs"]).value().unwrap();
    let replaygain = &derived["replaygain"];
    assert_eq!(
        replaygain["album_gain"],
        format!("{:.2} dB", -18.0 - album_lufs)
    );

    let base_pcm = pcm_sha256(&base);
    for format in ["flac", "aiff", "mp3"] {
        let path = out.join(format!("download.{format}"));
        if format != "mp3" {
            assert_eq!(pcm_sha256(&path), base_pcm, "{format}: PCM");
        }
        let tagged = lofty::read_from_path(&path).unwrap();
        let tag = tagged.primary_tag().unwrap();
        assert_eq!(tag.title().as_deref(), Some("Pipeline"), "{format}");
        assert_eq!(tag.artist().as_deref(), Some("Fixture Artist"), "{format}");
        assert_eq!(tag.album().as_deref(), Some("Fixture Album"), "{format}");
        assert_eq!(tag.track(), Some(3), "{format}");
        assert_eq!(tag.track_total(), Some(9), "{format}");
        assert_eq!(
            tag.get_string(ItemKey::ReplayGainAlbumGain),
            replaygain["album_gain"].as_str(),
            "{format}"
        );
        assert_eq!(
            tag.get_string(ItemKey::ReplayGainTrackGain),
            replaygain["track_gain"].as_str(),
            "{format}"
        );
        let pictures = tag.pictures();
        assert_eq!(pictures.len(), 1, "{format}");
        assert_eq!(pictures[0].data(), COVER, "{format}: cover");
    }
}
