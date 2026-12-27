use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use serde::Serialize;
use tracing::Level;
use tracing_subscriber::filter::Targets;
use tracing_subscriber::layer::SubscriberExt;
use tracing_subscriber::util::SubscriberInitExt;

use crate::base::Base;
use crate::fault::Class;
use crate::manifest::{self, IngestPolicy, Manifest};
use crate::measure::{Analysis, Measurements};
use crate::probe::{Report, Verdict};
use crate::progress::{self, Stage};
use crate::{album, base, caller, cancel, commit, derive, fault, measure, policy, probe, recipe};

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
    /// Print the recipe this build would report on each output, the stream's by bitrate
    Recipes,
    /// Print the JSON Schema of each manifest, the derive job, the progress events and the recipes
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
        /// What to run beside loudness and clipping, each once; none by default
        #[arg(long, value_enum, value_delimiter = ',')]
        analyses: Vec<Analysis>,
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
        Command::Recipes => return print_document(recipe::current()),
        Command::Schema => return print_document(Ok(manifest::schemas())),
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

fn print_document<Document: Serialize>(document: io::Result<Document>) -> ExitCode {
    let printed = document
        .and_then(|document| Ok(serde_json::to_vec_pretty(&document)?))
        .and_then(|mut text| {
            text.push(b'\n');
            progress::print(&text)
        });
    match printed {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => failed(&error),
    }
}

fn failed(error: &io::Error) -> ExitCode {
    match fault::class(error) {
        Class::Caller => {
            tracing::error!(%error, "caller error");
            ExitCode::from(EX_USAGE)
        }
        Class::Host => {
            tracing::error!(%error, "retryable");
            ExitCode::from(EX_TEMPFAIL)
        }
        Class::Internal => {
            tracing::error!(%error, "internal error");
            ExitCode::from(EX_SOFTWARE)
        }
    }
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
        Work::Ingest {
            path,
            analyses,
            out,
        } => ingest(path, analyses, out),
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
            let (policy, derived) = progress::stage(Stage::Derive, || {
                let job: derive::Job = caller::read_json(job)?;
                let policy = job.policy(&policy::DEFAULT.derive)?;
                let derived = derive::derive(base, &job, out, &policy)?;
                Ok((policy, derived))
            })?;
            Finished::of(manifest::Derive { policy, derived }, false)
        }
    }
}

fn ingest(path: &Path, analyses: &[Analysis], out: &Path) -> io::Result<Finished> {
    let wanted = measure::selection(analyses)?;
    let policy = policy::DEFAULT;
    let ingest_policy = IngestPolicy::of(&policy);
    let probed = progress::stage(Stage::Probe, || probe::probe(path, &policy))?;
    let probe = probed.report;
    let mut warnings = match probed.verdict {
        Verdict::Accepted { warnings } => warnings,
        Verdict::Refused { refusal } => {
            return Finished::of(
                manifest::Ingest::Refused {
                    policy: ingest_policy,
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
    let measured = progress::stage(Stage::Measure, || {
        measure::measure(&base_path, out, &wanted, &policy)
    });
    let (measurements, measure_warnings) = measured?;
    warnings.extend(measure_warnings);
    let original_redundant = original_redundant(&probe, &base, &measurements)?;
    Finished::of(
        manifest::Ingest::Accepted {
            policy: ingest_policy,
            warnings,
            original_redundant,
            probe,
            base,
            measurements,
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
