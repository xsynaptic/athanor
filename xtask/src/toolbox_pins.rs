use std::collections::BTreeMap;
use std::fs;
use std::path::Path;

const ETHERLOOM_DOCKERFILE: &str = "../etherloom/services/worker/Dockerfile";

// The toolbox stage on the left must start from the image the etherloom stage on the right does
const SHARED_STAGES: &[(&str, &str)] = &[("keybuild", "keybuild"), ("toolbox", "base")];

const ARCHITECTURES: &[&str] = &["amd64", "arm64"];

// A green test-full proves production's bytes only while the toolbox runs production's tools
pub(crate) fn match_etherloom(root: &Path) -> bool {
    let read = |path: &Path| {
        fs::read_to_string(path)
            .inspect_err(|error| eprintln!("xtask: {}: {error}", path.display()))
            .ok()
    };
    let Some(toolbox) = read(&root.join("Dockerfile")) else {
        return false;
    };
    let Some(etherloom) = read(&root.join(ETHERLOOM_DOCKERFILE)) else {
        return false;
    };
    let differences = differences(&parse(&toolbox), &parse(&etherloom));
    if differences.is_empty() {
        return true;
    }
    eprintln!("xtask: Dockerfile pins differ from {ETHERLOOM_DOCKERFILE}:");
    for difference in &differences {
        eprintln!("  {difference}");
    }
    false
}

#[derive(Default)]
struct Pins {
    args: BTreeMap<String, String>,
    // Keyed by the ARG the download block follows, then the architecture
    shas: BTreeMap<(String, String), String>,
    stages: BTreeMap<String, String>,
}

fn parse(dockerfile: &str) -> Pins {
    let mut pins = Pins::default();
    let mut last_arg = "";
    for line in dockerfile.lines().map(str::trim_start) {
        if let Some((name, value)) = line
            .strip_prefix("ARG ")
            .and_then(|arg| arg.split_once('='))
        {
            last_arg = name.trim();
            pins.args
                .insert(last_arg.to_owned(), value.trim().to_owned());
            continue;
        }
        if let Some(from) = line.strip_prefix("FROM ") {
            if let [image, "AS", stage] = from.split_whitespace().collect::<Vec<_>>()[..] {
                pins.stages.insert(stage.to_owned(), image.to_owned());
            }
            continue;
        }
        for architecture in ARCHITECTURES {
            if let Some(sha) = download_sha(line, architecture) {
                pins.shas.insert(
                    (last_arg.to_owned(), (*architecture).to_owned()),
                    sha.to_owned(),
                );
            }
        }
    }
    pins
}

fn download_sha<'line>(line: &'line str, architecture: &str) -> Option<&'line str> {
    let case = line.strip_prefix(architecture)?.strip_prefix(')')?;
    let (_, sha) = case.split_once("sha=")?;
    sha.split([' ', ';']).next()
}

fn differences(toolbox: &Pins, etherloom: &Pins) -> Vec<String> {
    let mut differences = Vec::new();
    let mut compare = |label: String, ours: &str, theirs: Option<&String>| {
        let theirs = theirs.map_or("absent", String::as_str);
        if ours != theirs {
            differences.push(format!("{label}: toolbox {ours}, etherloom {theirs}"));
        }
    };
    // QM_DSP_COMMIT is ours alone until etherloom builds qm-beats
    for (name, value) in &toolbox.args {
        if etherloom.args.contains_key(name) {
            compare(format!("ARG {name}"), value, etherloom.args.get(name));
        }
    }
    // Every download the toolbox verifies is one of etherloom's, so a missing one is drift
    for ((arg, architecture), sha) in &toolbox.shas {
        compare(
            format!("{architecture} sha of the {arg} download"),
            sha,
            etherloom.shas.get(&(arg.clone(), architecture.clone())),
        );
    }
    for (ours, theirs) in SHARED_STAGES {
        let label = if ours == theirs {
            format!("FROM of stage {ours}")
        } else {
            format!("FROM of stage {ours} (etherloom's {theirs})")
        };
        let image = toolbox.stages.get(*ours).map_or("absent", String::as_str);
        compare(label, image, etherloom.stages.get(*theirs));
    }
    differences
}

#[cfg(test)]
mod tests {
    use super::*;

    const ETHERLOOM: &str = "\
FROM debian:trixie-slim AS tools
ARG TARGETARCH
ARG FFMPEG_TAG=autobuild-2026-09-30-13-08
ARG FFMPEG_BUILD=ffmpeg-n8.1.3
RUN set -eux; \\
  case \"$TARGETARCH\" in \\
    amd64) slug=linux64;    sha=aaa ;; \\
    arm64) slug=linuxarm64; sha=bbb ;; \\
  esac
ARG FPCALC_VERSION=1.6.2
RUN case \"$TARGETARCH\" in \\
    amd64) arch=x86_64; sha=ccc ;; \\
    arm64) arch=arm64;  sha=ddd ;; \\
  esac
FROM debian:trixie-20261005-slim AS keybuild
ARG LIBKEYFINDER_VERSION=2.2.8
FROM node:24.22.2-trixie-slim AS base
ARG SOUNDSTRETCH_VERSION=2.4.0+ds-1
# `FROM base AS deps` ends the toolchain
FROM base AS deps
";

    fn report(toolbox: &str) -> Vec<String> {
        differences(&parse(toolbox), &parse(ETHERLOOM))
    }

    fn toolbox_from(etherloom: &str) -> String {
        etherloom.replace("AS base", "AS toolbox").replace(
            "ARG SOUNDSTRETCH_VERSION=2.4.0+ds-1",
            "ARG QM_DSP_COMMIT=4d2a",
        )
    }

    #[test]
    fn a_toolbox_on_etherloom_s_pins_passes_with_args_only_one_side_defines() {
        assert_eq!(report(&toolbox_from(ETHERLOOM)), Vec::<String>::new());
    }

    #[test]
    fn each_moved_pin_is_named() {
        let toolbox = toolbox_from(ETHERLOOM)
            .replace("autobuild-2026-09-30-13-08", "autobuild-2026-10-31-13-08")
            .replace("sha=ddd", "sha=eee")
            .replace("node:24.22.2-trixie-slim", "debian:trixie-slim");
        assert_eq!(
            report(&toolbox),
            [
                "ARG FFMPEG_TAG: toolbox autobuild-2026-10-31-13-08, etherloom autobuild-2026-09-30-13-08",
                "arm64 sha of the FPCALC_VERSION download: toolbox eee, etherloom ddd",
                "FROM of stage toolbox (etherloom's base): toolbox debian:trixie-slim, etherloom node:24.22.2-trixie-slim",
            ]
        );
    }

    #[test]
    fn a_download_or_stage_etherloom_lacks_is_named() {
        let toolbox = toolbox_from(ETHERLOOM)
            .replace("ARG FPCALC_VERSION", "ARG CHROMAPRINT_VERSION")
            .replace("AS keybuild", "AS keys");
        assert_eq!(
            report(&toolbox),
            [
                "amd64 sha of the CHROMAPRINT_VERSION download: toolbox ccc, etherloom absent",
                "arm64 sha of the CHROMAPRINT_VERSION download: toolbox ddd, etherloom absent",
                "FROM of stage keybuild: toolbox absent, etherloom debian:trixie-20261005-slim",
            ]
        );
    }

    // An edit that stops the parser reading a pin would drop it from the check silently
    #[test]
    fn the_committed_toolbox_exposes_every_pin_the_check_compares() {
        let pins = parse(include_str!("../../Dockerfile"));
        for name in [
            "FFMPEG_TAG",
            "FFMPEG_BUILD",
            "FPCALC_VERSION",
            "AUDIOWAVEFORM_VERSION",
            "LIBKEYFINDER_VERSION",
        ] {
            assert!(pins.args.contains_key(name), "ARG {name}");
        }
        for arg in ["FFMPEG_BUILD", "FPCALC_VERSION", "AUDIOWAVEFORM_VERSION"] {
            for architecture in ARCHITECTURES {
                let key = (arg.to_owned(), (*architecture).to_owned());
                assert_eq!(pins.shas.get(&key).map(String::len), Some(64), "{key:?}");
            }
        }
        for (stage, _) in SHARED_STAGES {
            assert!(pins.stages.contains_key(*stage), "stage {stage}");
        }
    }
}
