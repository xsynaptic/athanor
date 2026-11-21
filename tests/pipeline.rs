//! The real binary against the toolbox's pinned tools; `cargo xtask test-full` runs these, and they are ignored elsewhere

use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Mutex, OnceLock};
use std::thread;

use assert_cmd::cargo::cargo_bin_cmd;
use fixture_gen::ebu::{self, Expected};
use fixture_gen::{BeatPattern, Kind, Samples, Signal};
use lofty::file::TaggedFileExt;
use lofty::tag::{Accessor, ItemKey};
use media_ingest::measure::loudness::{Meter, Reading};
use media_ingest::{policy, probe};
use serde_json::{Value, json};

const MANIFEST: &str = "manifest.json";
const WORKERS: usize = 4;
// The base's rate, so the true-peak cases reach the meter without a resample
const EBU_RATE: u32 = 44_100;
const LOUDNESS_TOLERANCE_LU: f64 = 0.1;
const SAMPLE_PEAK_TOLERANCE_DB: f64 = 0.1;
const BPM_TOLERANCE: f64 = 0.01;
const DRIFT_TOLERANCE_BPM: f64 = 0.1;
// 48 kHz over 44.1 kHz
const STREAM_RATIO: (u64, u64) = (160, 147);
// ffmpeg 8.1's muxer pads short when a length falls 1 to 46 frames past a multiple of 1152
const MP3_LENGTHS: [usize; 5] = [44_927, 44_928, 44_929, 44_974, 44_975];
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
    reason = "The binary reads paths, so uploads, jobs and covers go to scratch files as etherloom writes them"
)]
fn write(directory: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let path = directory.join(name);
    fs::write(&path, bytes).unwrap();
    path
}

fn schemas() -> &'static Value {
    static SCHEMAS: OnceLock<Value> = OnceLock::new();
    SCHEMAS.get_or_init(|| {
        let output = cargo_bin_cmd!("media-ingest")
            .arg("schema")
            .output()
            .unwrap();
        assert!(output.status.success());
        serde_json::from_slice(&output.stdout).unwrap()
    })
}

fn assert_valid(contract: &str, instance: &Value) {
    let validator = jsonschema::validator_for(&schemas()[contract]).unwrap();
    let errors: Vec<String> = validator
        .iter_errors(instance)
        .map(|error| format!("{} at {}", error, error.instance_path()))
        .collect();
    assert!(errors.is_empty(), "{contract}: {errors:#?}");
}

// Every manifest the suite reads is checked against the schema etherloom validates with
fn run(contract: &str, args: &[&Path], out: &Path) -> Value {
    let output = cargo_bin_cmd!("media-ingest")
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
    run("ingest", &[upload], out)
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

// A recipe or ffmpeg change moves these first; accept the new snapshot only when the move is intended
// Keyed by architecture: ffmpeg's FLAC encoder picks its LPC coefficients with arch-specific float SIMD, so the same PCM encodes to different bytes
#[test]
#[ignore = "needs the toolbox's pinned tools; cargo xtask test-full runs it"]
fn bases_and_measure_files_keep_their_committed_bytes() {
    let mut table = String::new();
    for ingested in ingested() {
        let name = &ingested.name;
        let base = sha256(&ingested.manifest["base"]["file"]);
        assert_eq!(
            base,
            sha256(&ingested.again["base"]["file"]),
            "{name}: base differs on a second run"
        );
        let measurements = &ingested.manifest["measurements"];
        writeln!(
            table,
            "{name}\n  base  {base}\n  peaks {}\n  bands {}",
            sha256(&measurements["peaks"]["file"]),
            sha256(&measurements["bands"]["file"])
        )
        .unwrap();
    }
    insta::assert_snapshot!(format!("hashes-{}", std::env::consts::ARCH), table);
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
        assert_near(
            &format!("{name} integrated"),
            reading(&loudness["integrated_lufs"]),
            meter.integrated(),
            LOUDNESS_TOLERANCE_LU,
        );
        assert_near(
            &format!("{name} sample peak"),
            reading(&loudness["sample_peak_dbfs"]),
            meter.sample_peak(),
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
fn the_stream_follows_the_base_length_and_reproduces() {
    let (numerator, denominator) = STREAM_RATIO;
    for ingested in ingested() {
        let name = &ingested.name;
        let base_frames = frames(&ingested.out.join("base.flac"));
        let nearest = (2 * base_frames * numerator + denominator) / (2 * denominator);
        let stream = &ingested.manifest["stream"];
        assert_eq!(stream["valid_frames"], nearest, "{name}: stream length");
        assert_eq!(
            sha256(&stream["file"]),
            sha256(&ingested.again["stream"]["file"]),
            "{name}: stream differs on a second run"
        );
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

fn job(ingest: &Value, album: Option<&Value>, cover: &Path) -> Value {
    let readings = |loudness: &Value| {
        json!({
            "integrated_lufs": loudness["integrated_lufs"],
            "true_peak_dbtp": loudness["true_peak_dbtp"],
        })
    };
    let job = json!({
        "base_sha256": ingest["base"]["file"]["sha256"],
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

fn derive(base: &Path, job: &Value, directory: &Path) -> (Value, PathBuf) {
    let job_path = write(directory, "job.json", &serde_json::to_vec(job).unwrap());
    let out = directory.join("derived");
    let output = cargo_bin_cmd!("media-ingest")
        .arg("derive")
        .arg(base)
        .arg("--job")
        .arg(&job_path)
        .arg("--out")
        .arg(&out)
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
    (manifest, out)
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
        let (_, derived) = derive(&base, &job(&manifest, None, &cover), &directory);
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
        &[&ingest_out.join(MANIFEST)],
        &directory.join("album"),
    );
    let cover = write(&directory, "cover.jpg", COVER);
    let base = ingest_out.join("base.flac");
    let (derived, out) = derive(
        &base,
        &job(&ingested, Some(&album["album"]), &cover),
        &directory,
    );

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
