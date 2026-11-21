use std::fs;
use std::io::{self, BufReader};
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use serde::Serialize;
use tracing::Level;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::base::Base;
use crate::manifest::{self, IngestRecipe, Manifest};
use crate::measure::Measurements;
use crate::probe::{Report, Verdict};
use crate::progress::{self, Stage};
use crate::{album, base, caller, cancel, commit, derive, fault, measure, policy, probe, stream};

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
    #[command(flatten)]
    Work(Work),
    /// Print the JSON Schema of each manifest, the derive job and the progress events
    Schema,
}

// The commands that write a manifest into `--out`
#[derive(Subcommand)]
enum Work {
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

impl Work {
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
    manifest: Vec<u8>,
    refused: bool,
}

impl Finished {
    fn of<Body: Serialize>(body: Body, refused: bool) -> io::Result<Self> {
        Ok(Self {
            manifest: serde_json::to_vec(&Manifest::new(body))?,
            refused,
        })
    }
}

pub fn run() -> ExitCode {
    // Symphonia logs a line per header chunk it skips, which an upload can repeat a million times
    let quiet_decoder = Targets::new()
        .with_default(Level::INFO)
        .with_target("symphonia", Level::ERROR);
    tracing_subscriber::fmt()
        .json()
        .with_writer(io::stderr)
        .finish()
        .with(quiet_decoder)
        .init();
    let cli = match Cli::try_parse() {
        Ok(cli) => cli,
        Err(error) => return usage(&error),
    };
    let work = match cli.command {
        Command::Work(work) => work,
        Command::Schema => return schema(),
    };
    if let Err(error) = cancel::install() {
        return failed(&error);
    }
    let manifest = work.out().join(MANIFEST);
    if let Err(error) = remove_stale(&manifest) {
        return failed(&error);
    }
    let result = execute(&work);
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

fn schema() -> ExitCode {
    let printed = serde_json::to_vec_pretty(&manifest::schemas())
        .map_err(io::Error::from)
        .and_then(|mut document| {
            document.push(b'\n');
            progress::print(&document)
        });
    match printed {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => failed(&error),
    }
}

fn failed(error: &io::Error) -> ExitCode {
    if error.kind() == io::ErrorKind::InvalidInput {
        tracing::error!(%error, "caller error");
        return ExitCode::from(EX_USAGE);
    }
    if fault::is_host(error) {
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

fn write_manifest(path: &Path, manifest: &[u8]) -> io::Result<()> {
    if let Some(directory) = path.parent() {
        fs::create_dir_all(directory)?;
    }
    commit::commit(path, manifest)
}

fn execute(work: &Work) -> io::Result<Finished> {
    match work {
        Work::Probe { path, .. } => {
            let probed = progress::stage(Stage::Probe, || probe::probe(path, &policy::DEFAULT))?;
            let probe = probed.report;
            match probed.verdict {
                Verdict::Accepted { warnings } => {
                    Finished::of(manifest::Probe::Accepted { warnings, probe }, false)
                }
                Verdict::Refused { refusal } => {
                    Finished::of(manifest::Probe::Refused { refusal, probe }, true)
                }
            }
        }
        Work::Ingest { path, out } => ingest(path, out),
        Work::Album { manifests, .. } => {
            let album = progress::stage(Stage::Album, || {
                let tracks = manifests
                    .iter()
                    .map(|path| album::read_manifest(path))
                    .collect::<io::Result<Vec<_>>>()?;
                Ok(album::album(&tracks))
            })?;
            Finished::of(manifest::Album { album }, false)
        }
        Work::Derive { base, job, out } => {
            let policy = policy::DEFAULT.derive;
            let derived = progress::stage(Stage::Derive, || {
                derive::derive(base, &read_job(job)?, out, &policy)
            })?;
            Finished::of(
                manifest::Derive {
                    recipe: policy,
                    derived,
                },
                false,
            )
        }
    }
}

fn read_job(path: &Path) -> io::Result<derive::Job> {
    let file = BufReader::new(caller::open(path)?);
    serde_json::from_reader(file)
        .map_err(|error| caller::error(format!("{}: {error}", path.display())))
}

fn ingest(path: &Path, out: &Path) -> io::Result<Finished> {
    let policy = policy::DEFAULT;
    let recipe = IngestRecipe::of(&policy);
    let probed = progress::stage(Stage::Probe, || probe::probe(path, &policy))?;
    let probe = probed.report;
    let mut warnings = match probed.verdict {
        Verdict::Accepted { warnings } => warnings,
        Verdict::Refused { refusal } => {
            return Finished::of(
                manifest::Ingest::Refused {
                    recipe,
                    refusal,
                    probe,
                },
                true,
            );
        }
    };
    fs::create_dir_all(out)?;
    let (base, base_warnings) =
        progress::stage(Stage::Base, || base::make(path, &probe, out, &policy.base))?;
    warnings.extend(base_warnings);
    let base_path = out.join(base::FILE);
    let (measured, stream) = std::thread::scope(|scope| {
        let stream = scope.spawn(|| {
            progress::stage(Stage::Stream, || {
                stream::make(&base_path, out, &policy.stream)
            })
        });
        let measured = progress::stage(Stage::Measure, || {
            measure::measure(&base_path, out, &policy.analyzers)
        });
        let stream = stream
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("stream thread panicked")));
        (measured, stream)
    });
    let (measurements, measure_warnings) = measured?;
    warnings.extend(measure_warnings);
    let original_redundant = original_redundant(&probe, &base, &measurements)?;
    Finished::of(
        manifest::Ingest::Accepted {
            recipe,
            warnings,
            original_redundant,
            probe,
            base,
            measurements,
            stream: stream?,
        },
        false,
    )
}

// A passthrough base whose samples differ from the upload's is a pipeline fault, caught before the original can be deleted
fn original_redundant(probe: &Report, base: &Base, measured: &Measurements) -> io::Result<bool> {
    if !base.passthrough {
        return Ok(false);
    }
    if probe.pcm_sha256.as_deref() != Some(measured.pcm_sha256.as_str()) {
        return Err(io::Error::other(
            "passthrough base PCM differs from the upload's",
        ));
    }
    Ok(true)
}
