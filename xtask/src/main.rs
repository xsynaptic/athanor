#![expect(
    clippy::disallowed_methods,
    clippy::print_stderr,
    reason = "A dev tool that reads CARGO, runs cargo, docker and archive tools, writes files and reports to the terminal; the shipped binary's I/O rules do not apply"
)]

mod fixtures;
mod image;
mod local_fixtures;
mod soak;
mod test_full;

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

const USAGE: &str = "usage: cargo xtask <check|fix|test-full|image|audit|fixtures|local-fixtures|soak [seconds] [seed]>";

const CHECK_STEPS: &[&[&str]] = &[
    &["fmt", "--all", "--check"],
    &["shear", "--locked", "--deny-warnings"],
    &[
        "deny", "--locked", "check", "bans", "licenses", "sources", "-D", "warnings",
    ],
    &[
        "clippy",
        "--workspace",
        "--all-targets",
        "--locked",
        "--",
        "-D",
        "warnings",
    ],
    &["test", "--workspace", "--locked"],
];

const FIX_STEPS: &[&[&str]] = &[
    &["fmt", "--all"],
    &[
        "clippy",
        "--fix",
        "--allow-dirty",
        "--allow-staged",
        "--workspace",
        "--all-targets",
        "--locked",
    ],
];

const AUDIT_STEPS: &[&[&str]] = &[&["deny", "--locked", "check", "advisories", "-D", "warnings"]];

fn main() -> ExitCode {
    let mut args = env::args().skip(1);
    let task = args.next();
    let options: Vec<String> = args.collect();
    if !options.is_empty() && task.as_deref() != Some("soak") {
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    }

    let succeeded = match task.as_deref() {
        Some("check") => run_steps(CHECK_STEPS),
        Some("fix") => run_steps(FIX_STEPS) && run_steps(CHECK_STEPS),
        Some("test-full") => test_full::run(),
        Some("image") => image::build(),
        Some("audit") => run_steps(AUDIT_STEPS),
        Some("soak") => soak::run(&options),
        Some("fixtures") => fixtures::write(),
        Some("local-fixtures") => local_fixtures::cut(),
        Some(_) | None => {
            eprintln!("{USAGE}");
            false
        }
    };
    if !succeeded {
        return ExitCode::FAILURE;
    }
    ExitCode::SUCCESS
}

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("..")
}

fn run_steps(steps: &[&[&str]]) -> bool {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let workspace_root = workspace_root();
    steps.iter().all(|step| {
        quietly(
            Command::new(&cargo)
                .args(*step)
                .current_dir(&workspace_root),
        )
    })
}

// Output shows only on failure, so a passing step never buries the one that failed
fn quietly(command: &mut Command) -> bool {
    let shown = format!(
        "{} {}",
        command.get_program().to_string_lossy(),
        command
            .get_args()
            .map(|argument| argument.to_string_lossy())
            .collect::<Vec<_>>()
            .join(" ")
    );
    let output = match command.output() {
        Ok(output) => output,
        Err(error) => {
            eprintln!("xtask: could not run `{shown}`: {error}");
            return false;
        }
    };
    if output.status.success() {
        return true;
    }
    eprint!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    eprintln!("xtask: `{shown}` failed");
    false
}
