// Built here rather than found, so a run of one target never uses a stale fake

use std::fs;
use std::os::unix::fs::symlink;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

fn executable() -> &'static Path {
    static BUILT: OnceLock<PathBuf> = OnceLock::new();
    BUILT.get_or_init(|| {
        #[expect(
            clippy::disallowed_methods,
            reason = "The fake is an example target, which only cargo builds"
        )]
        let mut command = Command::new(env!("CARGO"));
        command
            .args(["build", "--locked", "--quiet", "--example", "fake-ffmpeg"])
            .arg("--message-format=json")
            .current_dir(env!("CARGO_MANIFEST_DIR"));
        if !cfg!(debug_assertions) {
            command.arg("--release");
        }
        let output = command.output().unwrap();
        assert!(
            output.status.success(),
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        String::from_utf8(output.stdout)
            .unwrap()
            .lines()
            .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
            .filter(|message| message["target"]["name"] == "fake-ffmpeg")
            .find_map(|message| message["executable"].as_str().map(PathBuf::from))
            .unwrap()
    })
}

const MODES: [&str; 9] = [
    "abort",
    "exit",
    "enospc",
    "cut-character",
    "cut-character-enospc",
    "stop-reading",
    "killed",
    "hang",
    "flood",
];

// `ffmpeg` for the front of PATH, and the fake under each mode's name (`ffmpeg-killed`) for a test that cannot set its environment
// Made once, since tests run in parallel
pub(crate) fn directory() -> &'static Path {
    static LINKED: OnceLock<PathBuf> = OnceLock::new();
    LINKED.get_or_init(|| {
        let directory = executable().with_extension("path");
        fs::create_dir_all(&directory).unwrap();
        let names = MODES.map(|mode| format!("ffmpeg-{mode}"));
        for name in std::iter::once("ffmpeg").chain(names.iter().map(String::as_str)) {
            let link = directory.join(name);
            if link.symlink_metadata().is_ok() {
                fs::remove_file(&link).unwrap();
            }
            symlink(executable(), &link).unwrap();
        }
        directory
    })
}
