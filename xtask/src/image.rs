use std::fs;
use std::process::Command;

use crate::{quietly, workspace_root};

const IMAGE: &str = "media-ingest";

pub(crate) fn build() -> bool {
    let root = workspace_root();
    let version = match fs::read_to_string(root.join("Cargo.toml")) {
        Ok(manifest) => package_version(&manifest),
        Err(error) => {
            eprintln!("xtask: {error}");
            return false;
        }
    };
    let Some(version) = version else {
        eprintln!("xtask: no [package] version in Cargo.toml");
        return false;
    };
    let tag = format!("{IMAGE}:{version}");
    let built = quietly(
        Command::new("docker")
            .args(["build", "--target", "image", "-t", &tag, "."])
            .current_dir(&root),
    );
    if built {
        eprintln!("xtask: built {tag}");
    }
    built
}

fn package_version(manifest: &str) -> Option<String> {
    let package = manifest.split("\n[package]\n").nth(1)?;
    let section = package.split("\n[").next()?;
    section.lines().find_map(|line| {
        let value = line.strip_prefix("version = ")?;
        Some(value.trim_matches('"').to_owned())
    })
}
