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
