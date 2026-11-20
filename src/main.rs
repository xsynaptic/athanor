use std::path::{Path, PathBuf};
use std::process::ExitCode;

use clap::{Parser, Subcommand};
use media_ingest::policy;
use serde_json::json;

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
    },
    Ingest {
        path: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
    // Ingest manifests of the release's tracks, in any order
    Album {
        #[arg(required = true)]
        manifests: Vec<PathBuf>,
    },
    Derive {
        base: PathBuf,
        #[arg(long)]
        job: PathBuf,
        #[arg(long)]
        out: PathBuf,
    },
}

#[expect(
    clippy::print_stdout,
    clippy::print_stderr,
    reason = "Prototype output; step 4 gives stdout one writer"
)]
fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .json()
        .with_writer(std::io::stderr)
        .init();
    let cli = Cli::parse();
    let result = match &cli.command {
        Command::Probe { path } => {
            media_ingest::probe::probe(path, &policy::DEFAULT).map(|report| (json!(report), true))
        }
        Command::Ingest { path, out } => ingest(path, out),
        Command::Album { manifests } => album(manifests),
        Command::Derive { base, job, out } => derive(base, job, out),
    };
    match result {
        Ok((output, accepted)) => {
            println!("{output}");
            if accepted {
                return ExitCode::SUCCESS;
            }
            ExitCode::from(65)
        }
        Err(error) => {
            eprintln!("{error}");
            ExitCode::from(70)
        }
    }
}

fn ingest(path: &Path, out: &Path) -> std::io::Result<(serde_json::Value, bool)> {
    let policy = policy::DEFAULT;
    let report = media_ingest::probe::probe(path, &policy)?;
    if report.refusal.is_some() {
        return Ok((json!({ "probe": report }), false));
    }
    std::fs::create_dir_all(out)?;
    let base_path = out.join("base.flac");
    let base = media_ingest::base::make(path, &report, &base_path, &policy.base)?;
    let (measurements, stream) = std::thread::scope(|scope| {
        let stream = scope.spawn(|| media_ingest::stream::make(&base_path, out, &policy.stream));
        let measurements = media_ingest::measure::measure(&base_path, out, &policy.analyzers);
        let stream = stream
            .join()
            .unwrap_or_else(|_| Err(std::io::Error::other("stream thread panicked")));
        (measurements, stream)
    });
    Ok((
        json!({ "probe": report, "base": base, "measurements": measurements?, "stream": stream? }),
        true,
    ))
}

fn album(manifests: &[PathBuf]) -> std::io::Result<(serde_json::Value, bool)> {
    let tracks = manifests
        .iter()
        .map(|path| media_ingest::album::read_manifest(path))
        .collect::<std::io::Result<Vec<_>>>()?;
    Ok((json!(media_ingest::album::album(&tracks)), true))
}

fn derive(base: &Path, job: &Path, out: &Path) -> std::io::Result<(serde_json::Value, bool)> {
    let job: media_ingest::derive::Job = serde_json::from_slice(&std::fs::read(job)?)?;
    let derived = media_ingest::derive::derive(base, &job, out, &policy::DEFAULT.derive)?;
    Ok((json!(derived), true))
}
