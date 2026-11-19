use std::path::PathBuf;
use std::process::ExitCode;

use clap::{Parser, Subcommand};

#[derive(Parser)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    Probe { path: PathBuf },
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
    match cli.command {
        Command::Probe { path } => match media_ingest::probe::probe(&path) {
            Ok(report) => match serde_json::to_string(&report) {
                Ok(json) => {
                    println!("{json}");
                    ExitCode::SUCCESS
                }
                Err(error) => {
                    eprintln!("{error}");
                    ExitCode::from(70)
                }
            },
            Err(error) => {
                eprintln!("{}: {error}", path.display());
                ExitCode::from(70)
            }
        },
    }
}
