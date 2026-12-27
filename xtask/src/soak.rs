use std::env;
use std::ffi::OsString;
use std::process::Command;

use crate::workspace_root;

pub(crate) fn run(options: &[String]) -> bool {
    let cargo = env::var_os("CARGO").unwrap_or_else(|| OsString::from("cargo"));
    let status = Command::new(cargo)
        .args(["run", "--release", "--locked", "--quiet"])
        .args(["--example", "soak", "--"])
        .args(options)
        .current_dir(workspace_root())
        .status();
    match status {
        Ok(status) if status.success() => true,
        Ok(status) => {
            eprintln!(
                "xtask: the soak ended with {status}; `current-case` in each target/soak/worker-* names the damaged file it was on"
            );
            false
        }
        Err(error) => {
            eprintln!("xtask: could not run the soak: {error}");
            false
        }
    }
}
