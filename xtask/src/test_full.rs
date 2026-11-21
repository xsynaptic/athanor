use std::path::Path;
use std::process::Command;

use crate::{quietly, toolbox_pins, workspace_root};

const IMAGE: &str = "media-ingest-toolbox";
// Kept between runs, so a test run does not fetch every crate again
const REGISTRY_VOLUME: &str = "media-ingest-cargo-registry";
// Apart from the host's target/, whose binaries are built for macOS
const TARGET_DIR: &str = "/work/target/toolbox";

// Release, as shipped, against the pinned tools; the toolbox-only tests are the ignored ones
pub(crate) fn run() -> bool {
    let root = match workspace_root().canonicalize() {
        Ok(root) => root,
        Err(error) => {
            eprintln!("xtask: {error}");
            return false;
        }
    };
    toolbox_pins::match_etherloom(&root) && quietly(&mut build(&root)) && quietly(&mut test(&root))
}

fn build(root: &Path) -> Command {
    let mut command = Command::new("docker");
    command
        .args(["build", "--build-context"])
        .arg(format!("etherloom={}", root.join("../etherloom").display()))
        .args(["-t", IMAGE, "."])
        .current_dir(root);
    command
}

fn test(root: &Path) -> Command {
    let mut command = Command::new("docker");
    command
        .args(["run", "--rm", "-v"])
        .arg(format!("{}:/work", root.display()))
        .args([
            "-v",
            &format!("{REGISTRY_VOLUME}:/usr/local/cargo/registry"),
        ])
        .args([
            "-e",
            &format!("CARGO_TARGET_DIR={TARGET_DIR}"),
            "-w",
            "/work",
        ])
        .args([
            IMAGE,
            "cargo",
            "test",
            "--workspace",
            "--release",
            "--locked",
        ])
        .args(["--", "--include-ignored"]);
    command
}
