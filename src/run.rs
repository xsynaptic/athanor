use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use serde_json::{Value, json};

use crate::progress::{self, Stage};
use crate::{album, base, cancel, commit, derive, measure, policy, probe, stream};

const MANIFEST: &str = "manifest.json";

// sysexits(3)
const EX_USAGE: u8 = 64;
const EX_DATAERR: u8 = 65;
const EX_SOFTWARE: u8 = 70;
const EX_TEMPFAIL: u8 = 75;

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Probe {
        path: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    Ingest {
        path: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    /// Ingest manifests of the release's tracks, in any order
    Album {
        #[arg(required = true)]
        manifests: Vec<PathBuf>,
        #[arg(long)]
        out: PathBuf,
    },
    Derive {
        base: PathBuf,
        #[arg(long)]
        job: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
}

impl Command {
    fn out(&self) -> &Path {
        match self {
            Self::Probe { out, .. }
            | Self::Ingest { out, .. }
            | Self::Album { out, .. }
            | Self::Derive { out, .. } => out,
        }
    }
}

struct Finished {
    manifest: Value,
    refused: bool,
}

pub fn run() -> ExitCode {
    tracing_subscriber::fmt()
        .json()
        .with_writer(io::stderr)
        .init();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => return usage(&error),
    };
    if let Err(error) = cancel::install() {
        return failed(&error);
    }
    let manifest = cli.command.out().join(MANIFEST);
    if let Err(error) = remove_stale(&manifest) {
        return failed(&error);
    }
    let result = execute(&cli.command);
    if cancel::requested() {
        tracing::warn!("cancelled by SIGTERM");
        return ExitCode::from(EX_TEMPFAIL);
    }
    let finished = match result {
        Ok(finished) => finished,
        Err(error) => return failed(&error),
    };
    if let Err(error) = write_manifest(&manifest, &finished.manifest) {
        return failed(&error);
    }
    if finished.refused {
        return ExitCode::from(EX_DATAERR);
    }
    ExitCode::SUCCESS
}

fn usage(error: &clap::Error) -> ExitCode {
    if let Err(print_error) = error.print() {
        tracing::error!(%print_error, "usage message not written");
    }
    if error.use_stderr() {
        return ExitCode::from(EX_USAGE);
    }
    ExitCode::SUCCESS
}

// A full disk is the box's state, not the file's or the code's
fn failed(error: &io::Error) -> ExitCode {
    if matches!(
        error.kind(),
        io::ErrorKind::StorageFull | io::ErrorKind::QuotaExceeded
    ) {
        tracing::error!(%error, "retryable");
        return ExitCode::from(EX_TEMPFAIL);
    }
    tracing::error!(%error, "internal error");
    ExitCode::from(EX_SOFTWARE)
}

// A manifest left by an earlier run would read as this run's success
fn remove_stale(manifest: &Path) -> io::Result<()> {
    match fs::remove_file(manifest) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error),
    }
}

fn write_manifest(path: &Path, manifest: &Value) -> io::Result<()> {
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    commit::commit(path, &serde_json::to_vec(manifest)?)
}

fn execute(command: &Command) -> io::Result<Finished> {
    match command {
        Command::Probe { path, .. } => {
            let report = progress::stage(Stage::Probe, || probe::probe(path, &policy::DEFAULT))?;
            Ok(Finished {
                refused: report.refusal.is_some(),
                manifest: json!({ "probe": report }),
            })
        }
        Command::Ingest { path, out } => ingest(path, out),
        Command::Album { manifests, .. } => {
            let album = progress::stage(Stage::Album, || {
                let tracks = manifests
                    .iter()
                    .map(|path| album::read_manifest(path))
                    .collect::<io::Result<Vec<_>>>()?;
                Ok(album::album(&tracks))
            })?;
            Ok(Finished {
                manifest: json!(album),
                refused: false,
            })
        }
        Command::Derive { base, job, out } => {
            let derived = progress::stage(Stage::Derive, || {
                let job: derive::Job = serde_json::from_slice(&fs::read(job)?)?;
                derive::derive(base, &job, out, &policy::DEFAULT.derive)
            })?;
            Ok(Finished {
                manifest: json!(derived),
                refused: false,
            })
        }
    }
}

fn ingest(path: &Path, out: &Path) -> io::Result<Finished> {
    let policy = policy::DEFAULT;
    let report = progress::stage(Stage::Probe, || probe::probe(path, &policy))?;
    if report.refusal.is_some() {
        return Ok(Finished {
            manifest: json!({ "probe": report }),
            refused: true,
        });
    }
    fs::create_dir_all(out)?;
    let base_path = out.join("base.flac");
    let base = progress::stage(Stage::Base, || {
        base::make(path, &report, &base_path, &policy.base)
    })?;
    let (measurements, stream) = std::thread::scope(|scope| {
        let stream = scope.spawn(|| {
            progress::stage(Stage::Stream, || {
                stream::make(&base_path, out, &policy.stream)
            })
        });
        let measurements = progress::stage(Stage::Measure, || {
            measure::measure(&base_path, out, &policy.analyzers)
        });
        let stream = stream
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("stream thread panicked")));
        (measurements, stream)
    });
    Ok(Finished {
        manifest: json!({
            "probe": report,
            "base": base,
            "measurements": measurements?,
            "stream": stream?,
        }),
        refused: false,
    })
}
