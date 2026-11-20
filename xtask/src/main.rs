#![expect(
    clippy::disallowed_methods,
    clippy::print_stderr,
    reason = "A dev tool that reads CARGO, runs cargo and archive tools, writes files and reports to the terminal; the shipped binary's I/O rules do not apply"
)]

mod base_compare;
mod bpm_eval;
mod corpus;
mod derive_compare;
mod fixtures;
mod local_fixtures;
mod measure_compare;
mod seam;

use std::env;
use std::ffi::OsString;
use std::path::PathBuf;
use std::process::{Command, ExitCode};

const USAGE: &str = "usage: cargo xtask <check|fix|audit|fixtures|local-fixtures|corpus <dir>|corpus-plan <dir>|base-compare <dir>|derive-compare <dir>|measure-compare <dir>|seam <release>|bpm-eval>";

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
    let argument = args.next();
    if args.next().is_some()
        || (argument.is_some()
            != matches!(
                task.as_deref(),
                Some(
                    "corpus"
                        | "corpus-plan"
                        | "base-compare"
                        | "derive-compare"
                        | "measure-compare"
                        | "seam"
                )
            ))
    {
        eprintln!("{USAGE}");
        return ExitCode::FAILURE;
    }

    let succeeded = match task.as_deref() {
        Some("check") => run_steps(CHECK_STEPS),
        Some("fix") => run_steps(FIX_STEPS) && run_steps(CHECK_STEPS),
        Some("audit") => run_steps(AUDIT_STEPS),
        Some("fixtures") => fixtures::write(),
        Some("local-fixtures") => local_fixtures::cut(),
        Some("corpus") => corpus::run(argument.as_deref().unwrap_or_default()),
        Some("corpus-plan") => corpus::plan(argument.as_deref().unwrap_or_default()),
        Some("base-compare") => base_compare::run(argument.as_deref().unwrap_or_default()),
        Some("derive-compare") => derive_compare::run(argument.as_deref().unwrap_or_default()),
        Some("measure-compare") => measure_compare::run(argument.as_deref().unwrap_or_default()),
        Some("seam") => seam::run(argument.as_deref().unwrap_or_default()),
        Some("bpm-eval") => bpm_eval::run(),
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

// Output shows only on failure, so a passing step never buries the one that failed
fn run_steps(steps: &[&[&str]]) -> bool {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let workspace_root = workspace_root();

    for step in steps {
        let output = match Command::new(&cargo)
            .args(*step)
            .current_dir(&workspace_root)
            .output()
        {
            Ok(output) => output,
            Err(error) => {
                eprintln!("xtask: could not run cargo: {error}");
                return false;
            }
        };
        if output.status.success() {
            continue;
        }
        eprint!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        eprintln!("xtask: `cargo {}` failed", step.join(" "));
        return false;
    }
    true
}
