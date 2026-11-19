use std::error::Error;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use serde_json::{Value, json};

use crate::workspace_root;

pub(crate) const IMAGE: &str = "media-ingest-toolbox";
const CONTAINER: &str = "media-ingest-corpus";
const SKIPPED_EXTENSIONS: &[&str] = &[
    "accurip", "bmp", "cue", "db", "ds_store", "ffp", "gif", "htm", "html", "ini", "jpeg", "jpg",
    "log", "m3u", "m3u8", "md5", "nfo", "pdf", "png", "sfv", "tsv", "txt", "url",
];
// framecrc's duration column sums to decoded frames
const FFMPEG_SCRIPT: &str = r#"
t="$(mktemp -d)"
ffprobe -v error -select_streams a:0 -show_entries stream=codec_name,sample_rate,channels,bits_per_raw_sample,bits_per_sample,sample_fmt,duration_ts:format=format_name -of json "$1" 2>/dev/null | tr -d '\n'
echo
ffmpeg -nostdin -v error -err_detect crccheck+bitstream+buffer -i "$1" \
  -map 0:a:0 -c:a "$2" -f hash -hash sha256 "$t/hash" \
  -map 0:a:0 -c:a "$2" -f framecrc "$t/frames" 2>"$t/errors"
echo "$?"
sed 's/^SHA256=//' "$t/hash" 2>/dev/null || echo
awk -F, '!/^#/ { total += $4 } END { print total + 0 }' "$t/frames" 2>/dev/null || echo 0
head -c 2000 "$t/errors"
rm -rf "$t"
"#;
const CONCURRENT_DECODES: usize = 4;

pub(crate) fn run(directory: &str) -> bool {
    let directory = match fs::canonicalize(directory) {
        Ok(directory) => directory,
        Err(error) => {
            eprintln!("xtask: {directory}: {error}");
            return false;
        }
    };
    match try_run(&directory) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("xtask: {error}");
            false
        }
    }
}

fn try_run(directory: &Path) -> Result<(), Box<dyn Error>> {
    let root = workspace_root();
    status(
        Command::new(cargo())
            .args([
                "build",
                "--release",
                "--locked",
                "--package",
                "media-ingest",
            ])
            .current_dir(&root),
    )?;
    status(
        Command::new("docker")
            .args(["build", "--quiet", "--build-context"])
            .arg(format!("etherloom={}", root.join("../etherloom").display()))
            .args(["-t", IMAGE, "."])
            .current_dir(&root)
            .stdout(Stdio::null()),
    )?;
    let binary = root.join("target/release/media-ingest");
    let corpus = fs::canonicalize(&root)?.join("target/corpus");
    let work = corpus.join("work");
    fs::create_dir_all(&corpus)?;
    let results_path = corpus.join("results.jsonl");
    let mut results = BufWriter::new(File::create(&results_path)?);

    let mut entries: Vec<PathBuf> = fs::read_dir(directory)?
        .map(|entry| entry.map(|entry| entry.path()))
        .collect::<Result<_, _>>()?;
    entries.sort();
    let mut rows = Vec::new();
    for entry in entries {
        let name = entry
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        let unpacked = if entry.is_dir() {
            None
        } else {
            match extension(&entry).as_str() {
                "zip" | "rar" => Some(unpack(&entry, &work)?),
                _ => continue,
            }
        };
        let group = unpacked.as_deref().unwrap_or(&entry);
        eprintln!("xtask: {name}");
        for row in compare_group(&binary, group)? {
            let row = json!({ "group": name, "member": row.0, "probe": row.1, "ffmpeg": row.2 });
            writeln!(results, "{row}")?;
            rows.push(row);
        }
        if unpacked.is_some() {
            fs::remove_dir_all(&work)?;
        }
    }
    results.flush()?;
    summarize(&rows);
    eprintln!("xtask: results in {}", results_path.display());
    Ok(())
}

fn cargo() -> std::ffi::OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into())
}

pub(crate) fn extension(path: &Path) -> String {
    path.extension().map_or_else(String::new, |extension| {
        extension.to_string_lossy().to_lowercase()
    })
}

pub(crate) fn unpack(archive: &Path, work: &Path) -> Result<PathBuf, Box<dyn Error>> {
    if work.exists() {
        fs::remove_dir_all(work)?;
    }
    fs::create_dir_all(work)?;
    let mut command = if extension(archive) == "zip" {
        // Legacy zips store Latin-1 names, which APFS refuses as raw bytes
        let mut command = Command::new("bsdtar");
        command
            .args(["--options", "zip:hdrcharset=ISO-8859-1", "-xf"])
            .arg(archive)
            .arg("-C")
            .arg(work);
        command
    } else {
        let mut command = Command::new("unrar");
        command
            .args(["x", "-inul", "-o+"])
            .arg(archive)
            .arg(format!("{}/", work.display()));
        command
    };
    status(&mut command)?;
    Ok(work.to_path_buf())
}

pub(crate) fn members(group: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut found = Vec::new();
    let mut pending = vec![group.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)? {
            let path = entry?.path();
            if path.is_dir() {
                pending.push(path);
                continue;
            }
            let hidden = path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with('.'));
            if hidden || SKIPPED_EXTENSIONS.contains(&extension(&path).as_str()) {
                continue;
            }
            found.push(path);
        }
    }
    found.sort();
    Ok(found)
}

type Row = (String, Value, Value);

fn compare_group(binary: &Path, group: &Path) -> Result<Vec<Row>, Box<dyn Error>> {
    let members = members(group)?;
    let relative: Vec<String> = members
        .iter()
        .map(|path| {
            path.strip_prefix(group)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    let probes: Vec<Value> = members
        .iter()
        .map(|path| probe(binary, path))
        .collect::<Result<_, _>>()?;

    remove_container();
    status(
        Command::new("docker")
            .args(["run", "-d", "--rm", "--name", CONTAINER, "-v"])
            .arg(format!("{}:/in:ro", group.display()))
            .args([IMAGE, "sleep", "infinity"])
            .stdout(Stdio::null()),
    )?;
    let jobs: Vec<(&String, &Value)> = relative.iter().zip(&probes).collect();
    let decoded = jobs
        .chunks(CONCURRENT_DECODES)
        .map(decode_chunk)
        .collect::<Result<Vec<_>, _>>()
        .map(|chunks| chunks.into_iter().flatten().collect::<Vec<_>>());
    remove_container();
    let decoded = decoded.map_err(|error| error.to_string())?;
    Ok(relative
        .into_iter()
        .zip(probes)
        .zip(decoded)
        .map(|((member, probe), decoded)| (member, probe, decoded))
        .collect())
}

fn decode_chunk(chunk: &[(&String, &Value)]) -> Result<Vec<Value>, Box<dyn Error + Send + Sync>> {
    thread::scope(|scope| {
        let handles: Vec<_> = chunk
            .iter()
            .map(|(member, probe)| {
                let codec = match probe["sample_format"].as_str() {
                    Some("f32") => "pcm_f32le",
                    Some("f64") => "pcm_f64le",
                    _ => "pcm_s32le",
                };
                scope.spawn(move || ffmpeg(member, codec))
            })
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| Err("ffmpeg thread panicked".into()))
            })
            .collect::<Result<Vec<_>, Box<dyn Error + Send + Sync>>>()
    })
}

fn remove_container() {
    let removed = Command::new("docker")
        .args(["rm", "-f", CONTAINER])
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status();
    if let Err(error) = removed {
        eprintln!("xtask: could not remove {CONTAINER}: {error}");
    }
}

fn probe(binary: &Path, path: &Path) -> Result<Value, Box<dyn Error>> {
    let output = Command::new(binary).arg("probe").arg(path).output()?;
    if !output.status.success() {
        return Ok(json!({
            "crashed": output.status.code(),
            "stderr": String::from_utf8_lossy(&output.stderr),
        }));
    }
    Ok(serde_json::from_slice(&output.stdout)?)
}

fn ffmpeg(member: &str, codec: &str) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let output = Command::new("docker")
        .args(["exec", CONTAINER, "sh", "-c", FFMPEG_SCRIPT, "sh"])
        .arg(format!("/in/{member}"))
        .arg(codec)
        .output()?;
    let text = String::from_utf8_lossy(&output.stdout).into_owned();
    let mut lines = text.splitn(5, '\n');
    let ffprobe = lines.next().unwrap_or_default();
    let exit = lines.next().unwrap_or_default().trim().parse::<i64>().ok();
    let sha256 = lines.next().unwrap_or_default().trim().to_owned();
    let frames = lines.next().unwrap_or_default().trim().parse::<u64>().ok();
    let errors = lines.next().unwrap_or_default().trim().to_owned();
    Ok(json!({
        "ffprobe": serde_json::from_str::<Value>(ffprobe).unwrap_or(Value::Null),
        "exit": exit,
        "sha256": sha256,
        "frames": frames,
        "errors": errors,
    }))
}

pub(crate) fn status(command: &mut Command) -> Result<(), Box<dyn Error>> {
    let program = command.get_program().to_string_lossy().into_owned();
    let result = command
        .status()
        .map_err(|error| format!("could not run {program}: {error}"))?;
    if !result.success() {
        return Err(format!("{program} failed with {result}").into());
    }
    Ok(())
}

#[expect(
    clippy::indexing_slicing,
    reason = "serde_json's Value index yields Null for a missing key and never panics"
)]
fn verdict(row: &Value) -> &'static str {
    let probe = &row["probe"];
    let ffmpeg = &row["ffmpeg"];
    if !probe["crashed"].is_null() {
        return "symphonia_crashed";
    }
    let ffmpeg_clean = ffmpeg["exit"] == 0 && ffmpeg["errors"] == "";
    let refusal = probe["refusal"]["code"].as_str();
    let same_pcm =
        probe["pcm_sha256"] == ffmpeg["sha256"] && probe["decoded_frames"] == ffmpeg["frames"];
    match (refusal, ffmpeg_clean) {
        (None, true) if same_pcm && same_header(probe, &ffmpeg["ffprobe"]["streams"][0]) => "agree",
        (None, true) if same_pcm => "header_mismatch",
        (None, true) => "pcm_mismatch",
        (None, false) => "symphonia_accepted_ffmpeg_errors",
        (Some(_), false) => "both_reject",
        (
            Some(
                "lossy_codec"
                | "sample_rate_too_low"
                | "sample_rate_too_high"
                | "bit_depth_too_low"
                | "too_many_channels"
                | "too_long"
                | "too_large",
            ),
            true,
        ) => "policy_refusal",
        (Some(_), true) => "symphonia_refused_ffmpeg_clean",
    }
}

fn same_header(probe: &Value, stream: &Value) -> bool {
    let number = |value: &Value| {
        value
            .as_u64()
            .or_else(|| value.as_str().and_then(|text| text.parse().ok()))
            .filter(|number| *number != 0)
    };
    let bits =
        number(&stream["bits_per_raw_sample"]).or_else(|| number(&stream["bits_per_sample"]));
    number(&stream["sample_rate"]) == probe["sample_rate"].as_u64()
        && number(&stream["channels"]) == probe["channels"].as_u64()
        && bits == probe["bits_per_sample"].as_u64()
        && number(&stream["duration_ts"]) == probe["claimed_frames"].as_u64()
}

#[expect(
    clippy::indexing_slicing,
    reason = "serde_json's Value index yields Null for a missing key and never panics"
)]
fn summarize(rows: &[Value]) {
    let mut counts: std::collections::BTreeMap<&str, usize> = std::collections::BTreeMap::new();
    let mut seconds = 0.0;
    let mut audio_seconds = 0.0;
    for row in rows {
        let verdict = verdict(row);
        *counts.entry(verdict).or_default() += 1;
        seconds += row["probe"]["decode_seconds"].as_f64().unwrap_or(0.0);
        if let (Some(frames), Some(rate)) = (
            row["probe"]["decoded_frames"].as_f64(),
            row["probe"]["sample_rate"].as_f64(),
        ) {
            audio_seconds += frames / rate;
        }
        if verdict != "agree" {
            eprintln!(
                "  {verdict}: {} / {}\n    probe {}\n    ffmpeg {}",
                row["group"], row["member"], row["probe"], row["ffmpeg"]
            );
        }
    }
    eprintln!("xtask: {} members", rows.len());
    for (verdict, count) in &counts {
        eprintln!("  {verdict}: {count}");
    }
    eprintln!(
        "  symphonia decode: {seconds:.1} s for {:.1} min of audio",
        audio_seconds / 60.0
    );
}
