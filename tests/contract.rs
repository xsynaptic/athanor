use std::fmt::Write as _;
use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use assert_cmd::cargo::{cargo_bin, cargo_bin_cmd};
use lofty::config::ParseOptions;
use lofty::file::AudioFile;
use lofty::flac::FlacFile;
use serde_json::Value;
use sha2::{Digest, Sha256};

const MANIFEST: &str = "manifest.json";
const DERIVE_BASE: &str = "flac-s16.flac";

fn scratch(name: &str) -> PathBuf {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("contract")
        .join(name);
    if directory.exists() {
        fs::remove_dir_all(&directory).unwrap();
    }
    fs::create_dir_all(&directory).unwrap();
    directory
}

#[expect(
    clippy::disallowed_methods,
    reason = "The binary reads a path, so the in-memory fixture goes to a scratch file"
)]
fn write_fixture(directory: &Path, name: &str) -> PathBuf {
    let path = directory.join(name);
    fs::write(&path, fixture_gen::build(name).unwrap().bytes).unwrap();
    path
}

fn manifest(out: &Path) -> Value {
    serde_json::from_slice(&fs::read(out.join(MANIFEST)).unwrap()).unwrap()
}

#[test]
fn an_accepted_probe_exits_0_with_stage_events_and_its_manifest() {
    let directory = scratch("accepted");
    let input = write_fixture(&directory, "flac-s16.flac");
    let out = directory.join("out");
    let assert = cargo_bin_cmd!("athanor")
        .arg("probe")
        .arg(&input)
        .arg("--out")
        .arg(&out)
        .assert()
        .code(0);
    let events: Vec<Value> = assert
        .get_output()
        .stdout
        .lines()
        .map(|line| serde_json::from_str(&line.unwrap()).unwrap())
        .collect();
    assert_eq!(events.len(), 2, "{events:?}");
    assert_eq!(events[0]["event"], "stage_started");
    assert_eq!(events[0]["stage"], "probe");
    assert_eq!(events[1]["event"], "stage_finished");
    assert!(events[1]["seconds"].as_f64().unwrap() >= 0.0);
    let manifest = manifest(&out);
    assert_eq!(manifest["schema_version"], 4);
    assert_eq!(manifest["tool"]["name"], "athanor");
    assert_eq!(manifest["tool"]["version"], env!("CARGO_PKG_VERSION"));
    assert_eq!(manifest["outcome"], "accepted");
    assert_eq!(manifest["warnings"], serde_json::json!([]));
    assert!(manifest.get("refusal").is_none());
}

#[test]
fn a_refused_upload_exits_65_with_its_manifest() {
    let directory = scratch("refused");
    let input = write_fixture(&directory, "rf64-s16.wav");
    let out = directory.join("out");
    cargo_bin_cmd!("athanor")
        .arg("ingest")
        .arg(&input)
        .arg("--out")
        .arg(&out)
        .assert()
        .code(65);
    let manifest = manifest(&out);
    assert_eq!(manifest["outcome"], "refused");
    assert_eq!(manifest["refusal"]["code"], "unsupported_format");
    assert_eq!(manifest["policy"]["base"]["sample_rate"], 44_100);
    assert!(manifest.get("base").is_none());
}

#[expect(
    clippy::disallowed_methods,
    reason = "The binary reads a path, so the in-memory upload goes to a scratch file"
)]
#[test]
fn an_upload_of_unknown_chunks_leaves_stderr_quiet() {
    let directory = scratch("unknown-chunks");
    let input = directory.join("unknown-chunks.caf");
    let signal = fixture_gen::Signal::sine(44_100, 4_410, &[997.0, 1499.0], -3.0);
    fs::write(
        &input,
        fixture_gen::caf_s16_after_unknown_chunks(&signal, 100_000).unwrap(),
    )
    .unwrap();
    let output = cargo_bin_cmd!("athanor")
        .arg("probe")
        .arg(&input)
        .arg("--out")
        .arg(directory.join("out"))
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(0));
    assert!(output.stderr.len() < 4096, "{} bytes", output.stderr.len());
}

#[test]
fn help_exits_0() {
    cargo_bin_cmd!("athanor").arg("--help").assert().code(0);
}

#[test]
fn a_usage_error_exits_64_without_a_manifest() {
    let directory = scratch("usage");
    let input = write_fixture(&directory, "flac-s16.flac");
    let out = directory.join("out");
    cargo_bin_cmd!("athanor")
        .arg("probe")
        .arg(&input)
        .arg("--out")
        .arg(&out)
        .arg("--unknown")
        .assert()
        .code(64);
    assert!(!out.join(MANIFEST).exists());
}

#[test]
fn analyses_are_a_list_of_known_names_each_once() {
    let directory = scratch("analyses");
    let input = write_fixture(&directory, "flac-s16.flac");
    let out = directory.join("out");
    for analyses in ["waveform,waveform", "waveform,tempo", ""] {
        let output = cargo_bin_cmd!("athanor")
            .arg("ingest")
            .arg(&input)
            .arg("--analyses")
            .arg(analyses)
            .arg("--out")
            .arg(&out)
            .output()
            .unwrap();
        assert_eq!(output.status.code(), Some(64), "{analyses:?}");
        assert!(output.stdout.is_empty(), "{analyses:?} started work");
        assert!(!out.join(MANIFEST).exists());
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "A manifest from an earlier run must not survive this one's failure"
)]
fn stale_manifest(out: &Path) {
    fs::create_dir_all(out).unwrap();
    fs::write(out.join(MANIFEST), b"{}").unwrap();
}

#[test]
fn a_missing_upload_exits_64_and_removes_a_stale_manifest() {
    let directory = scratch("missing");
    let out = directory.join("out");
    stale_manifest(&out);
    cargo_bin_cmd!("athanor")
        .arg("probe")
        .arg(directory.join("missing.flac"))
        .arg("--out")
        .arg(&out)
        .assert()
        .code(64);
    assert!(!out.join(MANIFEST).exists());
}

#[test]
fn a_directory_as_the_upload_exits_64() {
    let directory = scratch("directory-upload");
    cargo_bin_cmd!("athanor")
        .arg("ingest")
        .arg(&directory)
        .arg("--out")
        .arg(directory.join("out"))
        .assert()
        .code(64);
}

#[test]
fn an_upload_that_is_not_a_regular_file_exits_64() {
    let directory = scratch("device-upload");
    cargo_bin_cmd!("athanor")
        .arg("probe")
        .arg("/dev/null")
        .arg("--out")
        .arg(directory.join("out"))
        .assert()
        .code(64);
}

// The partial manifest's path is taken by a directory, so the commit fails after the probe succeeds
#[test]
fn an_internal_error_exits_70_and_removes_a_stale_manifest() {
    let directory = scratch("internal");
    let input = write_fixture(&directory, "flac-s16.flac");
    let out = directory.join("out");
    stale_manifest(&out);
    fs::create_dir_all(out.join("manifest.partial")).unwrap();
    cargo_bin_cmd!("athanor")
        .arg("probe")
        .arg(&input)
        .arg("--out")
        .arg(&out)
        .assert()
        .code(70);
    assert!(!out.join(MANIFEST).exists());
}

fn derive_exits(name: &str, job: &Value, cover: Option<&[u8]>) -> i32 {
    derive_fails(name, job, cover).0
}

#[expect(
    clippy::disallowed_methods,
    reason = "The job and cover are the caller's inputs, written here as a caller would"
)]
fn derive_fails(name: &str, job: &Value, cover: Option<&[u8]>) -> (i32, String) {
    let directory = scratch(name);
    let base = write_fixture(&directory, DERIVE_BASE);
    let job_path = directory.join("job.json");
    let mut job = job.clone();
    if let Some(cover) = cover {
        let cover_path = directory.join("cover.jpg");
        fs::write(&cover_path, cover).unwrap();
        job["cover"] = serde_json::json!({ "path": cover_path, "width": 1, "height": 1 });
    }
    fs::write(&job_path, serde_json::to_vec(&job).unwrap()).unwrap();
    let out = directory.join("out");
    let output = cargo_bin_cmd!("athanor")
        .arg("derive")
        .arg(&base)
        .arg("--job")
        .arg(&job_path)
        .arg("--out")
        .arg(&out)
        .output()
        .unwrap();
    assert!(!out.exists(), "{name}: wrote into --out");
    (
        output.status.code().unwrap(),
        String::from_utf8(output.stderr).unwrap(),
    )
}

fn base_sha256() -> String {
    Sha256::digest(fixture_gen::build(DERIVE_BASE).unwrap().bytes)
        .iter()
        .fold(String::new(), |mut hex, byte| {
            write!(hex, "{byte:02x}").unwrap();
            hex
        })
}

fn job(date: &str) -> Value {
    let reading = serde_json::json!({ "state": "absent", "reason": "digital_silence" });
    serde_json::json!({
        "base_sha256": base_sha256(),
        "renditions": [{ "rendition": "flac" }],
        "tags": { "title": "Fixture", "date": date },
        "track_loudness": { "integrated_lufs": reading, "true_peak_dbtp": reading },
        "album_loudness": null,
    })
}

// Each is checked before the encode, so none needs ffmpeg
#[test]
fn derive_caller_errors_exit_64() {
    assert_eq!(
        derive_exits("unparsable-job", &serde_json::json!({ "tags": 1 }), None),
        64
    );
    let mut other_base = job("2012-05-01");
    other_base["base_sha256"] = Value::from("0".repeat(64));
    assert_eq!(derive_exits("other-base", &other_base, None), 64);
    for (name, renditions) in [
        ("no-renditions", serde_json::json!([])),
        (
            "rendition-twice",
            serde_json::json!([
                { "rendition": "flac" },
                { "rendition": "mp3" },
                { "rendition": "flac" },
            ]),
        ),
        (
            "two-streams",
            serde_json::json!([
                { "rendition": "stream", "bitrate_kbps": 128 },
                { "rendition": "stream", "bitrate_kbps": 160 },
            ]),
        ),
        (
            "unknown-rendition",
            serde_json::json!([{ "rendition": "wav" }]),
        ),
        ("bare-name", serde_json::json!(["flac"])),
        ("no-bitrate", serde_json::json!([{ "rendition": "stream" }])),
        (
            "unlisted-bitrate",
            serde_json::json!([{ "rendition": "stream", "bitrate_kbps": 192 }]),
        ),
        (
            "a-bitrate-flac-has-not",
            serde_json::json!([{ "rendition": "flac", "bitrate_kbps": 128 }]),
        ),
    ] {
        let mut selection = job("2012-05-01");
        selection["renditions"] = renditions;
        assert_eq!(derive_exits(name, &selection, None), 64, "{name}");
    }
    let mut no_tempo = job("2012-05-01");
    no_tempo["tags"]["bpm"] = Value::from(0.0);
    assert_eq!(derive_exits("bad-bpm", &no_tempo, None), 64);
    assert_eq!(
        derive_exits("not-a-jpeg", &job("2012-05-01"), Some(b"GIF89a")),
        64
    );
    let oversized = [0xff_u8, 0xd8, 0xff]
        .into_iter()
        .chain(std::iter::repeat_n(0, 8 << 20))
        .collect::<Vec<_>>();
    assert_eq!(
        derive_exits("big-cover", &job("2012-05-01"), Some(&oversized)),
        64
    );
}

#[test]
fn a_tag_a_rendition_cannot_hold_exits_64_naming_both() {
    let stream = serde_json::json!({ "rendition": "stream", "bitrate_kbps": 128 });
    let mp3 = serde_json::json!({ "rendition": "mp3" });
    let aiff = serde_json::json!({ "rendition": "aiff" });
    let cases = [
        (
            &stream,
            "genre",
            serde_json::json!({ "genre": "Psytrance" }),
        ),
        (&stream, "label", serde_json::json!({ "label": "A Label" })),
        (
            &stream,
            "catalog_number",
            serde_json::json!({ "catalog_number": "CAT001" }),
        ),
        (&stream, "bpm", serde_json::json!({ "bpm": 145.5 })),
        (
            &stream,
            "compilation",
            serde_json::json!({ "compilation": true }),
        ),
        (
            &stream,
            "isrc",
            serde_json::json!({ "isrc": "XX0000000001" }),
        ),
        (
            &stream,
            "url",
            serde_json::json!({ "url": "https://example.com" }),
        ),
        (&stream, "comment", serde_json::json!({ "comment": "Any" })),
        (
            &stream,
            "track_number 0",
            serde_json::json!({ "track_number": 0, "track_total": 9 }),
        ),
        (
            &stream,
            "disc_total 70000",
            serde_json::json!({ "disc_number": 1, "disc_total": 70_000 }),
        ),
        (
            &stream,
            "track_total without track_number",
            serde_json::json!({ "track_total": 9 }),
        ),
        (
            &mp3,
            "disc_total without disc_number",
            serde_json::json!({ "disc_total": 2 }),
        ),
        (
            &stream,
            "disc_number 65536",
            serde_json::json!({ "disc_number": 65_536 }),
        ),
        (
            &aiff,
            "date 2012-05,",
            serde_json::json!({ "date": "2012-05" }),
        ),
        (
            &mp3,
            "date 2012-05-01T12,",
            serde_json::json!({ "date": "2012-05-01T12" }),
        ),
        (
            &mp3,
            "date 2012-05-01T12:30:15,",
            serde_json::json!({ "date": "2012-05-01T12:30:15" }),
        ),
        (
            &mp3,
            "genre (Live)",
            serde_json::json!({ "genre": "(Live)" }),
        ),
        (&aiff, "genre 17", serde_json::json!({ "genre": "17" })),
        (&mp3, "genre RX", serde_json::json!({ "genre": "RX" })),
        (
            &mp3,
            "url https://例え.jp",
            serde_json::json!({ "url": "https://例え.jp" }),
        ),
        (&mp3, "bpm 0.3", serde_json::json!({ "bpm": 0.3 })),
    ];
    for (rendition, lost, tags) in cases {
        let mut refused = job("2012");
        refused["renditions"] = serde_json::json!([{ "rendition": "flac" }, rendition]);
        refused["tags"] = tags;
        let (code, log) = derive_fails("lost-tag", &refused, None);
        assert_eq!(code, 64, "{lost}: {log}");
        let name = rendition["rendition"].as_str().unwrap();
        let expected = format!("the {name} cannot hold {lost}");
        assert!(log.contains(&expected), "{expected:?} not in {log}");
    }
}

const TEXTS: [&str; 11] = [
    "title",
    "artist",
    "album_artist",
    "album",
    "date",
    "genre",
    "label",
    "catalog_number",
    "isrc",
    "url",
    "comment",
];

#[test]
fn an_empty_text_or_a_nul_exits_64_in_every_rendition() {
    for name in TEXTS {
        for (value, expected) in [("", "is empty"), ("A\0B", "holds a NUL")] {
            let mut refused = job("2012");
            refused["tags"] = serde_json::json!({ name: value });
            let (code, log) = derive_fails("bad-text", &refused, None);
            assert_eq!(code, 64, "{name}: {log}");
            assert!(log.contains(&format!("{name} {expected}")), "{log}");
        }
    }
}

#[test]
fn a_date_that_is_not_whole_iso_8601_exits_64() {
    for date in [
        "2012-13-45",
        "2012-00-01",
        "2012-05-01T25:00",
        "2012-05-01T12:60",
        "0800",
        "20125",
        "20120501",
        "2012-5-1",
        "2012-05-01 12:30",
        "2012-05-01T12:30Z",
        "2012-05-01T12:30:00+02:00",
        " 2012",
    ] {
        let (code, log) = derive_fails("bad-date", &job(date), None);
        assert_eq!(code, 64, "{date}: {log}");
        assert!(log.contains(&format!("date {date}: ")), "{log}");
    }
}

#[test]
fn a_stream_alone_takes_no_cover_or_loudness() {
    let reading = serde_json::json!({ "state": "value", "value": -9.0 });
    let loudness = serde_json::json!({ "integrated_lufs": reading, "true_peak_dbtp": reading });
    let cover = serde_json::json!({ "path": "missing.jpg", "width": 1, "height": 1 });
    for (name, value) in [
        ("cover", &cover),
        ("track_loudness", &loudness),
        ("album_loudness", &loudness),
    ] {
        let mut refused = serde_json::json!({
            "base_sha256": base_sha256(),
            "renditions": [{ "rendition": "stream", "bitrate_kbps": 128 }],
        });
        refused[name] = value.clone();
        let (code, log) = derive_fails("stream-alone", &refused, None);
        assert_eq!(code, 64, "{name}: {log}");
        assert!(log.contains(&format!("{name} goes only into")), "{log}");
    }
}

#[test]
fn a_cover_without_a_size_exits_64() {
    for (width, height) in [(0, 1), (1, 0)] {
        let mut refused = job("2012");
        refused["cover"] =
            serde_json::json!({ "path": "cover.jpg", "width": width, "height": height });
        let (code, log) = derive_fails("cover-size", &refused, None);
        assert_eq!(code, 64, "{log}");
        assert!(log.contains("pixels"), "{log}");
    }
}

#[expect(
    clippy::disallowed_methods,
    reason = "The job is the caller's input, written here as a caller would"
)]
#[test]
fn flac_holds_what_id3_and_mp4_cannot() {
    let directory = scratch("flac-tags");
    let base = write_fixture(&directory, DERIVE_BASE);
    let mut job = job("2012-05");
    job["tags"] = serde_json::json!({
        "date": "2012-05",
        "genre": "(Live)",
        "url": "https://例え.jp/ü",
        "track_total": 9,
        "disc_number": 0,
        "bpm": 0.3,
    });
    let job_path = directory.join("job.json");
    fs::write(&job_path, serde_json::to_vec(&job).unwrap()).unwrap();
    let out = directory.join("out");
    cargo_bin_cmd!("athanor")
        .arg("derive")
        .arg(&base)
        .arg("--job")
        .arg(&job_path)
        .arg("--out")
        .arg(&out)
        .assert()
        .code(0);
    let mut file = fs::File::open(out.join("download.flac")).unwrap();
    let flac = FlacFile::read_from(&mut file, ParseOptions::new()).unwrap();
    let comments = flac.vorbis_comments().unwrap();
    for (key, value) in [
        ("DATE", "2012-05"),
        ("GENRE", "(Live)"),
        ("URL", "https://例え.jp/ü"),
        ("TRACKTOTAL", "9"),
        ("DISCNUMBER", "0"),
        ("BPM", "0.3"),
    ] {
        assert_eq!(comments.get(key), Some(value), "{key}");
    }
}

fn mode(path: &Path) -> u32 {
    fs::metadata(path).unwrap().permissions().mode()
}

#[expect(
    clippy::disallowed_methods,
    reason = "The job is the caller's input, written here as a caller would"
)]
#[test]
fn a_read_only_base_makes_a_download_as_writable_as_any_output() {
    let directory = scratch("read-only-base");
    let base = write_fixture(&directory, DERIVE_BASE);
    fs::set_permissions(&base, fs::Permissions::from_mode(0o444)).unwrap();
    let job_path = directory.join("job.json");
    fs::write(&job_path, serde_json::to_vec(&job("2012-05-01")).unwrap()).unwrap();
    let out = directory.join("out");
    cargo_bin_cmd!("athanor")
        .arg("derive")
        .arg(&base)
        .arg("--job")
        .arg(&job_path)
        .arg("--out")
        .arg(&out)
        .assert()
        .code(0);
    assert_eq!(mode(&out.join("download.flac")), mode(&out.join(MANIFEST)));
}

// Opening the FIFO would block until the timeout
#[expect(
    clippy::disallowed_methods,
    reason = "mkfifo has no std equivalent; the job is the caller's input, written here as a caller would"
)]
#[test]
fn a_fifo_as_the_base_exits_64() {
    let directory = scratch("fifo-base");
    let base = directory.join("base.flac");
    assert!(
        Command::new("mkfifo")
            .arg(&base)
            .status()
            .unwrap()
            .success()
    );
    let job_path = directory.join("job.json");
    fs::write(&job_path, serde_json::to_vec(&job("2012-05-01")).unwrap()).unwrap();
    cargo_bin_cmd!("athanor")
        .arg("derive")
        .arg(&base)
        .arg("--job")
        .arg(&job_path)
        .arg("--out")
        .arg(directory.join("out"))
        .timeout(Duration::from_secs(10))
        .assert()
        .code(64);
}

#[expect(
    clippy::disallowed_methods,
    reason = "The job is the caller's input, written here as a caller would"
)]
#[test]
fn derive_on_a_missing_base_exits_64() {
    let directory = scratch("missing-base");
    let job_path = directory.join("job.json");
    fs::write(&job_path, serde_json::to_vec(&job("2012-05-01")).unwrap()).unwrap();
    cargo_bin_cmd!("athanor")
        .arg("derive")
        .arg(directory.join("base.flac"))
        .arg("--job")
        .arg(&job_path)
        .arg("--out")
        .arg(directory.join("out"))
        .assert()
        .code(64);
}

#[expect(
    clippy::disallowed_methods,
    reason = "The manifest is the caller's input, written here as a caller would"
)]
#[test]
fn album_over_a_refused_ingest_manifest_exits_64() {
    let directory = scratch("album-refused");
    let track = directory.join("track.json");
    fs::write(
        &track,
        br#"{"schema_version":1,"outcome":"refused","refusal":{"code":"empty","detail":""}}"#,
    )
    .unwrap();
    cargo_bin_cmd!("athanor")
        .arg("album")
        .arg(&track)
        .arg("--out")
        .arg(directory.join("out"))
        .assert()
        .code(64);
}

// `ingest-v3.json` is what `athanor:0.3.3` wrote for the `wav-s16.wav` fixture, and the readings are its own `album`'s
#[test]
fn album_reads_a_stored_v3_ingest_manifest() {
    let directory = scratch("album-v3");
    let track = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/manifests/ingest-v3.json");
    let out = directory.join("out");
    cargo_bin_cmd!("athanor")
        .arg("album")
        .arg(&track)
        .arg("--out")
        .arg(&out)
        .assert()
        .code(0);
    let value = |value: f64| serde_json::json!({ "state": "value", "value": value });
    assert_eq!(
        manifest(&out)["album"],
        serde_json::json!({
            "tracks": 1,
            "integrated_lufs": value(-2.249_999_999_999_999_6),
            "range_lu": value(0.0),
            "sample_peak_dbfs": value(-2.999_987_817_242_862_7),
            "true_peak_dbtp": value(-2.982_285),
        })
    );
}

// The shape test: a change to any manifest, the derive job or the progress events shows up as a diff to accept
#[test]
fn schema_prints_every_contract() {
    let assert = cargo_bin_cmd!("athanor").arg("schema").assert().code(0);
    let printed = String::from_utf8(assert.get_output().stdout.clone()).unwrap();
    let schemas: Value = serde_json::from_str(&printed).unwrap();
    let names: Vec<&str> = schemas
        .as_object()
        .unwrap()
        .keys()
        .map(String::as_str)
        .collect();
    assert_eq!(
        names,
        [
            "album",
            "derive",
            "derive_job",
            "ingest",
            "probe",
            "progress_event",
            "recipes"
        ]
    );
    insta::assert_snapshot!("schema", printed);
}

#[test]
fn recipes_prints_the_current_pins() {
    let assert = cargo_bin_cmd!("athanor").arg("recipes").assert().code(0);
    let printed: Value = serde_json::from_slice(&assert.get_output().stdout).unwrap();
    assert_eq!(
        printed,
        serde_json::json!({
            "base": "077fa51e",
            "waveform": "f2510de4",
            "fingerprint": "f789992f",
            "flac": "6faf410e",
            "aiff": "87621b78",
            "mp3": "0f9fd96a",
            "stream": { "128": "d1d323ea", "160": "e3d2ef40" },
        })
    );
}

// The test holds the FIFO open from the start, since a SIGTERM that interrupts the child's open can leave it waiting for a writer already gone
#[expect(
    clippy::disallowed_methods,
    reason = "mkfifo and kill have no std equivalent"
)]
#[test]
fn sigterm_exits_75_without_a_manifest() {
    let directory = scratch("sigterm");
    let fifo = directory.join("track.json");
    assert!(
        Command::new("mkfifo")
            .arg(&fifo)
            .status()
            .unwrap()
            .success()
    );
    let mut held = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(&fifo)
        .unwrap();
    let out = directory.join("out");
    let mut child = Command::new(cargo_bin!("athanor"))
        .arg("album")
        .arg(&fifo)
        .arg("--out")
        .arg(&out)
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut started = String::new();
    BufReader::new(child.stdout.take().unwrap())
        .read_line(&mut started)
        .unwrap();
    assert!(started.contains("stage_started"), "{started}");
    // The shell's builtin, since the toolbox's Debian slim has no kill binary
    assert!(
        Command::new("sh")
            .arg("-c")
            .arg(format!("kill -TERM {}", child.id()))
            .status()
            .unwrap()
            .success()
    );
    held.write_all(b"{}").unwrap();
    let waiting = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        if waiting.elapsed() > Duration::from_secs(30) {
            child.kill().unwrap();
            panic!("still running 30 s after SIGTERM");
        }
        thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.code(), Some(75));
    assert!(!out.join(MANIFEST).exists());
}
