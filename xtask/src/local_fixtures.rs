use std::error::Error;
use std::fs::{self, File};
use std::path::Path;
use std::process::{Command, Stdio};

use crate::workspace_root;

const SEED_RELEASES: &str = "../etherloom/seed/releases";
const LOCAL_FIXTURES: &str = "fixtures/local";
// Gitignored with the excerpts: name, archive, member, start (m:ss), seconds, tab-separated
const INDEX: &str = "index.tsv";

struct Excerpt<'a> {
    name: &'a str,
    archive: &'a str,
    member: &'a str,
    start: &'a str,
    seconds: u32,
}

pub(crate) fn cut() -> bool {
    match try_cut() {
        Ok(count) => {
            eprintln!("xtask: cut {count} excerpts into {LOCAL_FIXTURES}/");
            true
        }
        Err(error) => {
            eprintln!("xtask: {error}");
            false
        }
    }
}

// Cuts only excerpts that are missing, so rerunning after adding a row is cheap
fn try_cut() -> Result<usize, Box<dyn Error>> {
    let root = workspace_root();
    let local = root.join(LOCAL_FIXTURES);
    let index_path = local.join(INDEX);
    let index = fs::read_to_string(&index_path).map_err(|error| {
        format!(
            "{}: {error}; it lists the excerpts to cut",
            index_path.display()
        )
    })?;
    let seed = root.join(SEED_RELEASES);
    let work = root.join("target/local-fixtures");
    fs::create_dir_all(&work)?;

    let mut count = 0;
    for line in index
        .lines()
        .filter(|line| !line.starts_with('#') && !line.trim().is_empty())
    {
        let excerpt = parse(line)?;
        let output = local.join(excerpt.name);
        if output.exists() {
            continue;
        }
        let extension = Path::new(excerpt.member)
            .extension()
            .and_then(|extension| extension.to_str())
            .ok_or_else(|| format!("{}: member has no extension", excerpt.name))?;
        let source = work.join(format!("source.{extension}"));
        extract(&seed.join(excerpt.archive), excerpt.member, &source)?;
        // A half-written excerpt would be skipped as present on the next run
        if let Err(error) = cut_excerpt(&excerpt, extension, &source, &output) {
            if output.exists() {
                fs::remove_file(&output)?;
            }
            return Err(error);
        }
        fs::remove_file(&source)?;
        count += 1;
    }
    Ok(count)
}

fn cut_excerpt(
    excerpt: &Excerpt<'_>,
    extension: &str,
    source: &Path,
    output: &Path,
) -> Result<(), Box<dyn Error>> {
    match extension {
        "flac" => run(Command::new("flac")
            .args(["--silent", "--force"])
            .arg(format!("--skip={}", excerpt.start))
            .arg(format!("--until=+0:{}", excerpt.seconds))
            .arg("--output-name")
            .arg(output)
            .arg(source)),
        "wav" => run(Command::new("ffmpeg")
            .args(["-nostdin", "-v", "error", "-ss", excerpt.start, "-t"])
            .arg(excerpt.seconds.to_string())
            .arg("-i")
            .arg(source)
            .args([
                "-c:a",
                "copy",
                "-map_metadata",
                "-1",
                "-fflags",
                "+bitexact",
            ])
            .arg(output)),
        other => Err(format!("{}: no cutter for .{other}", excerpt.name).into()),
    }
}

fn parse(line: &str) -> Result<Excerpt<'_>, Box<dyn Error>> {
    let fields: Vec<&str> = line.split('\t').collect();
    let [name, archive, member, start, seconds] = fields.as_slice() else {
        return Err(format!("index row needs five tab-separated fields: {line}").into());
    };
    Ok(Excerpt {
        name,
        archive,
        member,
        start,
        seconds: seconds.parse()?,
    })
}

fn extract(archive: &Path, member: &str, destination: &Path) -> Result<(), Box<dyn Error>> {
    let mut command = match archive.extension().and_then(|extension| extension.to_str()) {
        Some("zip") => {
            let mut command = Command::new("unzip");
            command.arg("-p").arg(archive).arg(member);
            command
        }
        Some("rar") => {
            let mut command = Command::new("unrar");
            command.args(["p", "-inul"]).arg(archive).arg(member);
            command
        }
        Some(_) | None => {
            return Err(format!("{}: not a zip or rar archive", archive.display()).into());
        }
    };
    run(command.stdout(Stdio::from(File::create(destination)?)))
}

fn run(command: &mut Command) -> Result<(), Box<dyn Error>> {
    let program = command.get_program().to_string_lossy().into_owned();
    let status = command
        .status()
        .map_err(|error| format!("could not run {program}: {error}"))?;
    if !status.success() {
        return Err(format!("{program} failed with {status}").into());
    }
    Ok(())
}
