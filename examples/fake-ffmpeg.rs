//! A stand-in for ffmpeg that fails as its mode names, so `cargo xtask check` covers child faults without Docker
//! The mode is the name it runs under (`ffmpeg-killed`), or `FAKE_FFMPEG` when it runs as plain `ffmpeg` from PATH
#![expect(
    clippy::disallowed_methods,
    clippy::print_stderr,
    clippy::print_stdout,
    reason = "A test double that reads its mode from the environment, signals itself and exits as a failing child would"
)]

use std::env;
use std::fs;
use std::io::{self, Read, Write};
use std::path::Path;
use std::process::{Command, ExitCode};
use std::thread;
use std::time::Duration;

const MODE: &str = "FAKE_FFMPEG";
// Written on start, so a test knows the child is running before it signals
const STARTED: &str = "FAKE_FFMPEG_STARTED";
// Long enough for a test to signal it, short enough that a failed test leaves no fake behind for long
const HANG: Duration = Duration::from_secs(60);

fn main() -> ExitCode {
    let mut arguments = env::args();
    let invoked = arguments.next().unwrap_or_default();
    let options: Vec<String> = arguments.collect();
    if let Some(started) = env::var_os(STARTED) {
        fs::write(started, b"").unwrap_or_else(|error| eprintln!("fake: {error}"));
    }
    let reads_stdin = options.iter().any(|arg| arg == "pipe:0");
    let named = Path::new(&invoked)
        .file_name()
        .and_then(|name| name.to_str()?.strip_prefix("ffmpeg-"))
        .map(str::to_owned);
    if named.is_none() && options.first().map(String::as_str) == Some("-version") {
        println!("ffmpeg version fake");
        return ExitCode::SUCCESS;
    }
    let mode = named.unwrap_or_else(|| env::var(MODE).unwrap_or_default());
    match mode.as_str() {
        "exit" => {
            drain(reads_stdin);
            eprintln!("fake: conversion failed");
            ExitCode::from(1)
        }
        "enospc" => {
            drain(reads_stdin);
            eprintln!("Error writing trailer of base.flac.partial: No space left on device");
            ExitCode::from(228)
        }
        "cut-character" => {
            drain(reads_stdin);
            log_cut_character();
            eprintln!("Number of samples: 1");
            ExitCode::SUCCESS
        }
        "cut-character-enospc" => {
            drain(reads_stdin);
            log_cut_character();
            eprintln!("Error writing trailer of base.flac.partial: No space left on device");
            ExitCode::from(228)
        }
        "stop-reading" => {
            let mut head = [0_u8; 4096];
            let _read = io::stdin().read(&mut head);
            ExitCode::SUCCESS
        }
        "killed" => {
            drain_some(reads_stdin);
            kill_self()
        }
        "abort" => {
            drain_some(reads_stdin);
            std::process::abort()
        }
        "hang" => {
            thread::sleep(HANG);
            ExitCode::from(4)
        }
        "flood" => {
            drain(reads_stdin);
            let mut stdout = io::stdout().lock();
            let chunk = vec![0_u8; 1 << 16];
            loop {
                if let Err(error) = stdout.write_all(&chunk) {
                    eprintln!("fake: av_interleaved_write_frame(): {error}");
                    return ExitCode::from(1);
                }
            }
        }
        other => {
            eprintln!("fake: unknown {MODE} {other:?}");
            ExitCode::from(2)
        }
    }
}

// ffmpeg cuts a logged tag at 255 bytes, even in the middle of a character
fn log_cut_character() {
    if let Err(error) = io::stderr().write_all(b"  title : \xc3\n") {
        eprintln!("fake: {error}");
    }
}

fn drain(reads_stdin: bool) {
    if reads_stdin {
        let _drained = io::copy(&mut io::stdin(), &mut io::sink());
    }
}

fn drain_some(reads_stdin: bool) {
    if reads_stdin {
        let mut head = [0_u8; 4096];
        let _read = io::stdin().read(&mut head);
    }
}

// As the OOM killer ends a child; through the shell, since std has no kill
fn kill_self() -> ExitCode {
    let sent = Command::new("sh")
        .arg("-c")
        .arg(format!("kill -KILL {}", std::process::id()))
        .status();
    eprintln!("fake: still alive after kill -KILL: {sent:?}");
    ExitCode::from(3)
}
