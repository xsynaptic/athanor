use std::fs;
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use assert_cmd::cargo::{cargo_bin, cargo_bin_cmd};
use serde_json::Value;

const MANIFEST: &str = "manifest.json";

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
    let assert = cargo_bin_cmd!("media-ingest")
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
    assert!(manifest(&out)["probe"]["refusal"].is_null());
}

#[test]
fn a_refused_upload_exits_65_with_its_manifest() {
    let directory = scratch("refused");
    let input = write_fixture(&directory, "rf64-s16.wav");
    let out = directory.join("out");
    cargo_bin_cmd!("media-ingest")
        .arg("ingest")
        .arg(&input)
        .arg("--out")
        .arg(&out)
        .assert()
        .code(65);
    assert_eq!(
        manifest(&out)["probe"]["refusal"]["code"],
        "unsupported_format"
    );
}

#[test]
fn help_exits_0() {
    cargo_bin_cmd!("media-ingest")
        .arg("--help")
        .assert()
        .code(0);
}

#[test]
fn a_usage_error_exits_64_without_a_manifest() {
    let directory = scratch("usage");
    let input = write_fixture(&directory, "flac-s16.flac");
    let out = directory.join("out");
    cargo_bin_cmd!("media-ingest")
        .arg("probe")
        .arg(&input)
        .arg("--out")
        .arg(&out)
        .arg("--unknown")
        .assert()
        .code(64);
    assert!(!out.join(MANIFEST).exists());
}

#[expect(
    clippy::disallowed_methods,
    reason = "A manifest from an earlier run must not survive this one's failure"
)]
#[test]
fn an_internal_error_exits_70_and_removes_a_stale_manifest() {
    let directory = scratch("internal");
    let out = directory.join("out");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join(MANIFEST), b"{}").unwrap();
    cargo_bin_cmd!("media-ingest")
        .arg("probe")
        .arg(directory.join("missing.flac"))
        .arg("--out")
        .arg(&out)
        .assert()
        .code(70);
    assert!(!out.join(MANIFEST).exists());
}

// album blocks opening the FIFO until the test writes to it, so SIGTERM always lands mid-run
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
    let out = directory.join("out");
    let mut child = Command::new(cargo_bin!("media-ingest"))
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
    assert!(
        Command::new("kill")
            .arg("-TERM")
            .arg(child.id().to_string())
            .status()
            .unwrap()
            .success()
    );
    fs::OpenOptions::new()
        .write(true)
        .open(&fifo)
        .unwrap()
        .write_all(b"{}")
        .unwrap();
    assert_eq!(child.wait().unwrap().code(), Some(75));
    assert!(!out.join(MANIFEST).exists());
}
