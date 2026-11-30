//! The tool's exit codes when the ffmpeg it runs fails, against the fake in `examples/fake-ffmpeg.rs`

#[path = "support/fake_ffmpeg.rs"]
mod fake_ffmpeg;

use std::env;
use std::ffi::OsString;
use std::fs;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use assert_cmd::cargo::cargo_bin;

const MANIFEST: &str = "manifest.json";
// Stereo s32 at 44.1 kHz for 10.5 s feeds 3.7 MB, well past what a pipe holds
const UPLOAD: &str = "wav-s16.wav";
const STARTED_WITHIN: Duration = Duration::from_secs(30);

struct Run {
    out: PathBuf,
    command: Command,
}

#[expect(
    clippy::disallowed_methods,
    reason = "The binary reads a path, and its children find ffmpeg on PATH, which the fake leads"
)]
fn ingest(name: &str, mode: &str) -> Run {
    let directory = PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        .join("children")
        .join(name);
    if directory.exists() {
        fs::remove_dir_all(&directory).unwrap();
    }
    fs::create_dir_all(&directory).unwrap();
    let upload = directory.join(UPLOAD);
    fs::write(&upload, fixture_gen::build(UPLOAD).unwrap().bytes).unwrap();
    let mut path = OsString::from(fake_ffmpeg::directory());
    path.push(":");
    path.push(env::var_os("PATH").unwrap_or_default());
    let out = directory.join("out");
    let mut command = Command::new(cargo_bin!("athanor"));
    command
        .arg("ingest")
        .arg(&upload)
        .arg("--out")
        .arg(&out)
        .env("PATH", path)
        .env("FAKE_FFMPEG", mode)
        .env("FAKE_FFMPEG_STARTED", directory.join("started"));
    Run { out, command }
}

fn exit_code(output: &Output) -> Option<i32> {
    output.status.code()
}

// No manifest and no output under its final name, so the caller finds nothing to upload
fn assert_nothing_committed(out: &Path) {
    assert!(!out.join(MANIFEST).exists());
    assert!(!out.join("base.flac").exists());
}

#[test]
fn a_child_that_fails_exits_70() {
    for mode in ["exit", "stop-reading", "abort"] {
        let mut run = ingest(mode, mode);
        let output = run.command.output().unwrap();
        assert_eq!(
            exit_code(&output),
            Some(70),
            "{mode}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_nothing_committed(&run.out);
    }
}

#[test]
fn a_child_the_kernel_killed_or_a_full_disk_exits_75() {
    for mode in ["killed", "enospc", "cut-character-enospc"] {
        let mut run = ingest(mode, mode);
        let output = run.command.output().unwrap();
        assert_eq!(
            exit_code(&output),
            Some(75),
            "{mode}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
        assert_nothing_committed(&run.out);
    }
}

// Callers cancel by signalling the tool's process group, so ffmpeg takes the SIGTERM too
#[expect(
    clippy::disallowed_methods,
    reason = "kill has no std equivalent; the shell's builtin, since the toolbox has no kill binary, and without `--`, which dash's refuses"
)]
#[test]
fn sigterm_to_the_group_while_a_child_runs_exits_75() {
    let mut run = ingest("sigterm", "hang");
    let started = run.out.with_file_name("started");
    let mut child = run
        .command
        .process_group(0)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let waiting = Instant::now();
    while !started.exists() {
        assert!(waiting.elapsed() < STARTED_WITHIN, "the fake never started");
        thread::sleep(Duration::from_millis(20));
    }
    assert!(
        Command::new("sh")
            .arg("-c")
            .arg(format!("kill -TERM -{}", child.id()))
            .status()
            .unwrap()
            .success()
    );
    assert_eq!(child.wait().unwrap().code(), Some(75));
    assert_nothing_committed(&run.out);
}
