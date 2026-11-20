mod header;
mod report;

use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io::{BufRead, BufReader, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::thread;
use std::time::{Duration, Instant};

use serde_json::{Value, json};

use crate::workspace_root;

pub(crate) const IMAGE: &str = "media-ingest-toolbox";
const CONTAINER: &str = "media-ingest-corpus";
const SKIPPED_EXTENSIONS: &[&str] = &[
    "accurip", "bmp", "cue", "db", "ds_store", "ffp", "gif", "htm", "html", "ini", "jpeg", "jpg",
    "log", "m3u", "m3u8", "md5", "nfo", "pdf", "png", "sfv", "tsv", "txt", "url",
];
const NESTED_ARCHIVES: &[&str] = &["7z", "bz2", "gz", "rar", "tar", "tgz", "xz", "zip"];
const LOSSY_EXTENSIONS: &[&str] = &["aac", "m4a", "mp3", "ogg", "opus", "wma"];
// framecrc's duration column sums to decoded frames
const FFMPEG_SCRIPT: &str = r#"
t="$(mktemp -d)"
timeout 300 ffprobe -v error -select_streams a:0 -show_entries stream=codec_name,sample_rate,channels,bits_per_raw_sample,bits_per_sample,sample_fmt,duration_ts:format=format_name -of json "$1" 2>/dev/null | tr -d '\n'
echo
timeout 1800 ffmpeg -nostdin -v error -err_detect crccheck+bitstream+buffer -i "$1" \
  -map 0:a:0 -c:a "$2" -f hash -hash sha256 "$t/hash" \
  -map 0:a:0 -c:a "$2" -f framecrc "$t/frames" 2>"$t/errors"
echo "$?"
sed 's/^SHA256=//' "$t/hash" 2>/dev/null || echo
awk -F, '!/^#/ { total += $4 } END { print total + 0 }' "$t/frames" 2>/dev/null || echo 0
head -c 2000 "$t/errors"
rm -rf "$t"
"#;
const WORKERS: usize = 4;
// The probe's own budget ends at 10 min of CPU; anything past this is a hang
const PROBE_TIMEOUT: Duration = Duration::from_mins(20);
const FFMPEG_TIMEOUT: Duration = Duration::from_mins(40);
const SPACE_MARGIN: u64 = 4 << 30;
// A healthy USB disk reads 80 to 150 MB/s; far under that, stop before hammering bad sectors
const SLOW_READ_BYTES_PER_SECOND: f64 = 4e6;
const SLOW_READ_MIN_BYTES: u64 = 128 << 20;
const READ_ERROR_MARKERS: &[&str] = &[
    "Input/output error",
    "Device not configured",
    "Operation timed out",
    "Resource busy",
];

#[derive(Clone, Copy, PartialEq, Eq)]
enum Kind {
    Archive,
    Folder,
    Loose,
    Lossy,
    WavDuplicate,
    Ignored,
}

impl Kind {
    fn label(self) -> &'static str {
        match self {
            Self::Archive => "archive",
            Self::Folder => "folder",
            Self::Loose => "loose",
            Self::Lossy => "lossy",
            Self::WavDuplicate => "wav_duplicate",
            Self::Ignored => "ignored",
        }
    }

    fn is_read(self) -> bool {
        matches!(self, Self::Archive | Self::Folder | Self::Loose)
    }
}

struct Entry {
    path: PathBuf,
    name: String,
    kind: Kind,
    bytes: u64,
    format_token: String,
}

struct Paths {
    directory: PathBuf,
    state: PathBuf,
    work: PathBuf,
    results: PathBuf,
    binary: PathBuf,
}

pub(crate) fn run(directory: &str) -> bool {
    report_outcome(paths(directory).and_then(|paths| try_run(&paths)))
}

pub(crate) fn plan(directory: &str) -> bool {
    report_outcome(paths(directory).and_then(|paths| try_plan(&paths).map(|_| ())))
}

fn report_outcome(outcome: Result<(), Box<dyn Error>>) -> bool {
    match outcome {
        Ok(()) => true,
        Err(error) => {
            eprintln!("xtask: {error}");
            false
        }
    }
}

fn paths(directory: &str) -> Result<Paths, Box<dyn Error>> {
    let directory = fs::canonicalize(directory).map_err(|error| format!("{directory}: {error}"))?;
    let root = fs::canonicalize(workspace_root())?;
    let name = directory
        .file_name()
        .map_or_else(|| "root".into(), |name| name.to_string_lossy().into_owned());
    let state = root.join("target/corpus").join(name);
    if state.starts_with(&directory) {
        return Err(format!("{} would put work inside the corpus", state.display()).into());
    }
    Ok(Paths {
        work: state.join("work"),
        results: state.join("results.jsonl"),
        binary: root.join("target/release/media-ingest"),
        directory,
        state,
    })
}

fn try_plan(paths: &Paths) -> Result<Vec<Entry>, Box<dyn Error>> {
    fs::create_dir_all(&paths.state)?;
    let entries = list_entries(&paths.directory)?;
    let done = load_rows(&paths.results)?.0;
    let mut listing = String::from("kind\tbytes\tformat_token\tdone\tname\n");
    let mut totals: BTreeMap<&str, (usize, u64)> = BTreeMap::new();
    let mut pending = (0_usize, 0_u64, 0_u64);
    for entry in &entries {
        let is_done = done.contains(&entry.name);
        std::fmt::Write::write_fmt(
            &mut listing,
            format_args!(
                "{}\t{}\t{}\t{}\t{}\n",
                entry.kind.label(),
                entry.bytes,
                entry.format_token,
                is_done,
                entry.name
            ),
        )?;
        let total = totals.entry(entry.kind.label()).or_default();
        total.0 += 1;
        total.1 += entry.bytes;
        if entry.kind.is_read() && !is_done {
            pending.0 += 1;
            pending.1 += entry.bytes;
            pending.2 = pending.2.max(entry.bytes);
        }
    }
    fs::write(paths.state.join("listing.tsv"), listing)?;
    eprintln!(
        "xtask: {} entries in {}",
        entries.len(),
        paths.directory.display()
    );
    for (kind, (count, bytes)) in &totals {
        eprintln!("  {kind}: {count}, {}", gigabytes(*bytes));
    }
    eprintln!(
        "  to read: {} entries, {}, largest {}; {} done already",
        pending.0,
        gigabytes(pending.1),
        gigabytes(pending.2),
        done.len()
    );
    eprintln!(
        "  local free: {}, needed per entry: twice its size plus {}",
        gigabytes(free_bytes(&paths.state)?),
        gigabytes(SPACE_MARGIN)
    );
    eprintln!("  listing in {}", paths.state.join("listing.tsv").display());
    Ok(entries)
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Byte counts stay far below 2^52"
)]
fn gigabytes(bytes: u64) -> String {
    format!("{:.2} GB", bytes as f64 / 1e9)
}

fn try_run(paths: &Paths) -> Result<(), Box<dyn Error>> {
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
    let entries = try_plan(paths)?;
    let done = load_rows(&paths.results)?.0;
    let pending: Vec<&Entry> = entries
        .iter()
        .filter(|entry| entry.kind.is_read() && !done.contains(&entry.name))
        .collect();
    let left: u64 = pending.iter().map(|entry| entry.bytes).sum();

    remove_container();
    status(
        Command::new("docker")
            .args(["run", "-d", "--rm", "--name", CONTAINER, "-v"])
            .arg(format!("{}:/in:ro", paths.state.display()))
            .args([IMAGE, "sleep", "infinity"])
            .stdout(Stdio::null()),
    )?;
    eprintln!(
        "xtask: `touch {}` stops the run after the current entry",
        paths.state.join("stop").display()
    );
    let outcome = process(paths, &pending, left);
    remove_container();
    if paths.work.exists() {
        fs::remove_dir_all(&paths.work)?;
    }
    let (_, groups, members) = load_rows(&paths.results)?;
    let summary = report::write(
        &paths.state,
        &paths.directory.display().to_string(),
        &groups,
        &members,
    )?;
    eprintln!("xtask: {summary}");
    eprintln!(
        "xtask: report in {}",
        paths.state.join("report.md").display()
    );
    outcome
}

fn process(paths: &Paths, pending: &[&Entry], mut left: u64) -> Result<(), Box<dyn Error>> {
    let started = Instant::now();
    let mut read_so_far = 0_u64;
    for (index, entry) in pending.iter().enumerate() {
        let stop = paths.state.join("stop");
        if stop.exists() {
            fs::remove_file(&stop)?;
            eprintln!("xtask: stop file found; rerun to resume");
            return Ok(());
        }
        let (group, rows, slow) = process_entry(paths, entry)?;
        append(&paths.results, &rows, &group)?;
        left -= entry.bytes;
        read_so_far += entry.bytes;
        eprintln!(
            "xtask: [{}/{}] {}: {}, {}",
            index + 1,
            pending.len(),
            entry.name,
            progress(&group, &rows),
            remaining(started.elapsed(), read_so_far, left)
        );
        if slow {
            return Err(format!(
                "{} read slower than {SLOW_READ_BYTES_PER_SECOND:.0} B/s; stopped to spare the drive, check it before resuming",
                entry.name
            )
            .into());
        }
    }
    Ok(())
}

#[expect(
    clippy::cast_precision_loss,
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Byte counts stay far below 2^52 and the estimate is coarse"
)]
fn remaining(elapsed: Duration, read: u64, left: u64) -> String {
    if read == 0 {
        return String::new();
    }
    let seconds = elapsed.as_secs_f64() / read as f64 * left as f64;
    let minutes = (seconds / 60.0) as u64;
    format!(
        "{} left, about {}h{:02}m",
        gigabytes(left),
        minutes / 60,
        minutes % 60
    )
}

fn progress(group: &Value, rows: &[Value]) -> String {
    let mut verdicts: BTreeMap<&str, usize> = BTreeMap::new();
    for row in rows {
        *verdicts.entry(report::verdict(row)).or_default() += 1;
    }
    let verdicts: Vec<String> = verdicts
        .iter()
        .map(|(verdict, count)| format!("{count} {verdict}"))
        .collect();
    format!(
        "{} at {:.0} MB/s, {}{}",
        gigabytes(group["bytes"].as_u64().unwrap_or(0)),
        group["read_mb_s"].as_f64().unwrap_or(0.0),
        if verdicts.is_empty() {
            "no members".into()
        } else {
            verdicts.join(", ")
        },
        if group["unpack_ok"] == false {
            ", UNPACK FAILED"
        } else {
            ""
        }
    )
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Byte counts stay far below 2^52"
)]
fn process_entry(
    paths: &Paths,
    entry: &Entry,
) -> Result<(Value, Vec<Value>, bool), Box<dyn Error>> {
    ensure_drive(&paths.directory, entry)?;
    let free = free_bytes(&paths.state)?;
    if free < entry.bytes * 2 + SPACE_MARGIN {
        return Err(format!(
            "{} free locally, {} needs {}; free space and rerun to resume",
            gigabytes(free),
            entry.name,
            gigabytes(entry.bytes * 2 + SPACE_MARGIN)
        )
        .into());
    }
    if paths.work.exists() {
        fs::remove_dir_all(&paths.work)?;
    }
    fs::create_dir_all(&paths.work)?;
    let started = Instant::now();
    let copied = copy_in(entry, &paths.work)?;
    let read_seconds = started.elapsed().as_secs_f64();
    let stderr = String::from_utf8_lossy(&copied.stderr).into_owned();
    if READ_ERROR_MARKERS
        .iter()
        .any(|marker| stderr.contains(marker))
    {
        return Err(format!(
            "read error on {}, stopped to spare the drive: {stderr}",
            entry.name
        )
        .into());
    }
    if !copied.status.success() {
        ensure_drive(&paths.directory, entry)?;
    }
    let rate = entry.bytes as f64 / read_seconds.max(1e-6);
    let slow = entry.bytes >= SLOW_READ_MIN_BYTES && rate < SLOW_READ_BYTES_PER_SECOND;

    let files = all_files(&paths.work)?;
    let mut members = members(&paths.work)?;
    members.retain(|path| !NESTED_ARCHIVES.contains(&extension(path).as_str()));
    let started = Instant::now();
    let rows = compare_members(&paths.binary, &paths.work, &members)
        .map_err(|error| format!("{}: {error}", entry.name))?
        .into_iter()
        .map(|mut row| {
            if let Some(object) = row.as_object_mut() {
                object.insert("group".into(), entry.name.clone().into());
            }
            row
        })
        .collect();
    let group = json!({
        "kind": "group",
        "group": entry.name,
        "entry_kind": entry.kind.label(),
        "format_token": entry.format_token,
        "bytes": entry.bytes,
        "read_seconds": read_seconds,
        "read_mb_s": rate / 1e6,
        "slow_read": slow,
        "unpack_ok": copied.status.success(),
        "unpack_stderr": stderr.chars().take(4000).collect::<String>(),
        "files": files.len(),
        "extensions": extension_counts(&files),
        "nested_archives": files.iter().filter(|path| NESTED_ARCHIVES.contains(&extension(path).as_str())).map(|path| relative(path, &paths.work)).collect::<Vec<_>>(),
        "odd_names": files.iter().map(|path| relative(path, &paths.work)).filter(|name| is_odd_name(name)).take(20).collect::<Vec<_>>(),
        "members": members.len(),
        "compare_seconds": started.elapsed().as_secs_f64(),
    });
    fs::remove_dir_all(&paths.work)?;
    Ok((group, rows, slow))
}

fn ensure_drive(directory: &Path, entry: &Entry) -> Result<(), Box<dyn Error>> {
    if !directory.is_dir() || !entry.path.exists() {
        return Err(format!(
            "{} is gone (drive unmounted?); stopped, rerun to resume",
            entry.path.display()
        )
        .into());
    }
    Ok(())
}

// The only reads of the corpus: one sequential pass per entry into local work
fn copy_in(entry: &Entry, work: &Path) -> Result<Output, Box<dyn Error>> {
    let mut command = match entry.kind {
        Kind::Archive => unpack_command(&entry.path, work),
        Kind::Folder => {
            let mut command = Command::new("cp");
            command
                .arg("-R")
                .arg(format!("{}/.", entry.path.display()))
                .arg(work);
            command
        }
        Kind::Loose | Kind::Lossy | Kind::WavDuplicate | Kind::Ignored => {
            let mut command = Command::new("cp");
            command.arg(&entry.path).arg(work);
            command
        }
    };
    Ok(command.stdin(Stdio::null()).output()?)
}

fn list_entries(directory: &Path) -> Result<Vec<Entry>, Box<dyn Error>> {
    let mut entries = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        let name = path
            .file_name()
            .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
        let metadata = fs::symlink_metadata(&path)?;
        let stem = path
            .file_stem()
            .map_or_else(String::new, |stem| stem.to_string_lossy().into_owned());
        let format_token = stem
            .rsplit(" - ")
            .next()
            .unwrap_or_default()
            .trim()
            .to_owned();
        let extension = extension(&path);
        let upper = format_token.to_uppercase();
        let lossy_name = upper.contains("MP3")
            && !["FLAC", "WAV", "AIF", "LOSSLESS"]
                .iter()
                .any(|word| upper.contains(word));
        let kind = if name.starts_with('.') || metadata.is_symlink() {
            Kind::Ignored
        } else if metadata.is_dir() {
            if lossy_name {
                Kind::Lossy
            } else {
                Kind::Folder
            }
        } else if extension == "zip" || extension == "rar" {
            if lossy_name {
                Kind::Lossy
            } else {
                Kind::Archive
            }
        } else if LOSSY_EXTENSIONS.contains(&extension.as_str()) {
            Kind::Lossy
        } else if SKIPPED_EXTENSIONS.contains(&extension.as_str()) {
            Kind::Ignored
        } else {
            Kind::Loose
        };
        let bytes = if metadata.is_dir() {
            folder_bytes(&path)?
        } else {
            metadata.len()
        };
        entries.push(Entry {
            path,
            name,
            kind,
            bytes,
            format_token,
        });
    }
    entries.sort_by(|left, right| left.name.cmp(&right.name));
    mark_wav_duplicates(&mut entries);
    Ok(entries)
}

// The operator skipped WAV copies of releases the vault also holds as FLAC
fn mark_wav_duplicates(entries: &mut [Entry]) {
    let release = |entry: &Entry| {
        let stem = entry
            .name
            .rsplit_once('.')
            .map_or(entry.name.as_str(), |(stem, _)| stem);
        let stem = if entry.kind == Kind::Folder {
            entry.name.as_str()
        } else {
            stem
        };
        stem.rsplit_once(" - ")
            .map_or(stem, |(release, _)| release)
            .to_lowercase()
    };
    let flac: BTreeSet<String> = entries
        .iter()
        .filter(|entry| entry.kind.is_read() && entry.format_token.to_uppercase().contains("FLAC"))
        .map(release)
        .collect();
    for entry in entries.iter_mut() {
        let is_wav = entry.format_token.to_uppercase().contains("WAV");
        if matches!(entry.kind, Kind::Archive | Kind::Folder)
            && is_wav
            && flac.contains(&release(entry))
        {
            entry.kind = Kind::WavDuplicate;
        }
    }
}

fn folder_bytes(folder: &Path) -> Result<u64, Box<dyn Error>> {
    Ok(all_files(folder)?
        .iter()
        .map(|path| fs::symlink_metadata(path).map_or(0, |metadata| metadata.len()))
        .sum())
}

fn all_files(folder: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    let mut found = Vec::new();
    let mut pending = vec![folder.to_path_buf()];
    while let Some(directory) = pending.pop() {
        for entry in fs::read_dir(&directory)? {
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_dir() {
                pending.push(entry.path());
            } else if kind.is_file() {
                found.push(entry.path());
            }
        }
    }
    found.sort();
    Ok(found)
}

fn relative(path: &Path, base: &Path) -> String {
    path.strip_prefix(base)
        .unwrap_or(path)
        .to_string_lossy()
        .into_owned()
}

// Latin-1 readings of CP437 and CP850 bytes land in the C1 controls
fn is_odd_name(name: &str) -> bool {
    name.chars()
        .any(|character| character == '\u{fffd}' || character.is_control())
}

fn extension_counts(files: &[PathBuf]) -> BTreeMap<String, usize> {
    let mut counts = BTreeMap::new();
    for path in files {
        *counts.entry(extension(path)).or_default() += 1;
    }
    counts
}

type Rows = (BTreeSet<String>, Vec<Value>, Vec<Value>);

fn load_rows(results: &Path) -> Result<Rows, Box<dyn Error>> {
    let mut done = BTreeSet::new();
    let mut groups = Vec::new();
    let mut members: BTreeMap<(String, String), Value> = BTreeMap::new();
    if !results.exists() {
        return Ok((done, groups, Vec::new()));
    }
    for line in BufReader::new(File::open(results)?).lines() {
        let Ok(row) = serde_json::from_str::<Value>(&line?) else {
            eprintln!("xtask: skipping a partial line in {}", results.display());
            continue;
        };
        let group = row
            .get("group")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        if row.get("kind").and_then(Value::as_str) == Some("group") {
            done.insert(group);
            groups.push(row);
            continue;
        }
        let member = row
            .get("member")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_owned();
        members.insert((group, member), row);
    }
    let members = members
        .into_values()
        .filter(|row| {
            row.get("group")
                .and_then(Value::as_str)
                .is_some_and(|group| done.contains(group))
        })
        .collect();
    Ok((done, groups, members))
}

// A group's rows land in one write, its group row last, so a crash leaves it undone
fn append(results: &Path, rows: &[Value], group: &Value) -> Result<(), Box<dyn Error>> {
    let mut text = String::new();
    for row in rows.iter().chain(std::iter::once(group)) {
        text.push_str(&row.to_string());
        text.push('\n');
    }
    let mut file = OpenOptions::new().create(true).append(true).open(results)?;
    file.write_all(text.as_bytes())?;
    file.sync_data()?;
    Ok(())
}

fn free_bytes(path: &Path) -> Result<u64, Box<dyn Error>> {
    let output = Command::new("df").arg("-k").arg(path).output()?;
    let text = String::from_utf8_lossy(&output.stdout);
    let available = text
        .lines()
        .nth(1)
        .and_then(|line| line.split_whitespace().nth(3))
        .and_then(|field| field.parse::<u64>().ok())
        .ok_or("could not read free space from df")?;
    Ok(available * 1024)
}

fn cargo() -> std::ffi::OsString {
    std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into())
}

pub(crate) fn extension(path: &Path) -> String {
    path.extension().map_or_else(String::new, |extension| {
        extension.to_string_lossy().to_lowercase()
    })
}

fn unpack_command(archive: &Path, work: &Path) -> Command {
    if extension(archive) == "zip" {
        // Legacy zips store Latin-1 names, which APFS refuses as raw bytes
        let mut command = Command::new("bsdtar");
        command
            .args(["--options", "zip:hdrcharset=ISO-8859-1", "-xf"])
            .arg(archive)
            .arg("-C")
            .arg(work);
        return command;
    }
    let mut command = Command::new("unrar");
    command
        .args(["x", "-inul", "-o+"])
        .arg(archive)
        .arg(format!("{}/", work.display()));
    command
}

pub(crate) fn unpack(archive: &Path, work: &Path) -> Result<PathBuf, Box<dyn Error>> {
    if work.exists() {
        fs::remove_dir_all(work)?;
    }
    fs::create_dir_all(work)?;
    status(&mut unpack_command(archive, work))?;
    Ok(work.to_path_buf())
}

pub(crate) fn members(group: &Path) -> Result<Vec<PathBuf>, Box<dyn Error>> {
    Ok(all_files(group)?
        .into_iter()
        .filter(|path| {
            let hidden = path
                .file_name()
                .is_some_and(|name| name.to_string_lossy().starts_with('.'));
            !hidden && !SKIPPED_EXTENSIONS.contains(&extension(path).as_str())
        })
        .collect())
}

type Compared = Vec<(usize, Result<Value, String>)>;

fn compare_members(binary: &Path, work: &Path, members: &[PathBuf]) -> Result<Vec<Value>, String> {
    let next = AtomicUsize::new(0);
    let mut results: Compared = thread::scope(|scope| {
        let handles: Vec<_> = (0..WORKERS)
            .map(|_| scope.spawn(|| compare_worker(binary, work, members, &next)))
            .collect();
        handles
            .into_iter()
            .flat_map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|_| vec![(usize::MAX, Err("worker panicked".into()))])
            })
            .collect()
    });
    results.sort_by_key(|(index, _)| *index);
    results.into_iter().map(|(_, row)| row).collect()
}

fn compare_worker(binary: &Path, work: &Path, members: &[PathBuf], next: &AtomicUsize) -> Compared {
    let mut done = Vec::new();
    loop {
        let index = next.fetch_add(1, Ordering::Relaxed);
        let Some(path) = members.get(index) else {
            return done;
        };
        done.push((index, compare_member(binary, work, index, path)));
    }
}

fn compare_member(binary: &Path, work: &Path, index: usize, path: &Path) -> Result<Value, String> {
    let member = relative(path, work);
    let probe = probe(
        binary,
        path,
        &work.with_extension("probe").join(index.to_string()),
    );
    let codec = match probe.get("sample_format").and_then(Value::as_str) {
        Some("f32") => "pcm_f32le",
        Some("f64") => "pcm_f64le",
        _ => "pcm_s32le",
    };
    let ffmpeg = ffmpeg(&member, codec)?;
    Ok(json!({
        "kind": "member",
        "member": member,
        "probe": probe,
        "ffmpeg": ffmpeg,
        "header": header::facts(path),
    }))
}

fn output_with_timeout(command: &mut Command, limit: Duration) -> std::io::Result<Option<Output>> {
    let mut child = command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take();
    let mut stderr = child.stderr.take();
    let stdout = thread::spawn(move || drain(stdout.as_mut()));
    let stderr = thread::spawn(move || drain(stderr.as_mut()));
    let deadline = Instant::now() + limit;
    let status = loop {
        if let Some(status) = child.try_wait()? {
            break Some(status);
        }
        if Instant::now() > deadline {
            child.kill()?;
            child.wait()?;
            break None;
        }
        thread::sleep(Duration::from_millis(50));
    };
    let stdout = stdout.join().unwrap_or_default();
    let stderr = stderr.join().unwrap_or_default();
    Ok(status.map(|status| Output {
        status,
        stdout,
        stderr,
    }))
}

fn drain(stream: Option<&mut impl Read>) -> Vec<u8> {
    let mut buffer = Vec::new();
    if let Some(stream) = stream
        && let Err(error) = stream.read_to_end(&mut buffer)
    {
        eprintln!("xtask: lost child output: {error}");
    }
    buffer
}

// Exit 65 is a refusal, which the report records like any other probe
fn probe(binary: &Path, path: &Path, out: &Path) -> Value {
    let mut command = Command::new(binary);
    command.arg("probe").arg(path).arg("--out").arg(out);
    let output = match output_with_timeout(&mut command, PROBE_TIMEOUT) {
        Ok(Some(output)) => output,
        Ok(None) => return json!({ "timed_out": true }),
        Err(error) => {
            return json!({ "crashed": -2, "stderr": format!("could not run probe: {error}") });
        }
    };
    if !matches!(output.status.code(), Some(0 | 65)) {
        return json!({
            "crashed": output.status.code(),
            "stderr": String::from_utf8_lossy(&output.stderr),
        });
    }
    let manifest = fs::read(out.join("manifest.json"))
        .map_err(|error| error.to_string())
        .and_then(|bytes| {
            serde_json::from_slice::<Value>(&bytes).map_err(|error| error.to_string())
        });
    if let Err(error) = fs::remove_dir_all(out) {
        eprintln!("xtask: could not remove {}: {error}", out.display());
    }
    match manifest {
        Ok(manifest) => manifest.get("probe").cloned().unwrap_or(Value::Null),
        Err(error) => {
            json!({ "crashed": -1, "stderr": format!("unreadable probe manifest: {error}") })
        }
    }
}

// A failing docker exec means the toolbox, not the file, so it stops the run
fn ffmpeg(member: &str, codec: &str) -> Result<Value, String> {
    let output = output_with_timeout(
        Command::new("docker")
            .args(["exec", CONTAINER, "sh", "-c", FFMPEG_SCRIPT, "sh"])
            .arg(format!("/in/work/{member}"))
            .arg(codec),
        FFMPEG_TIMEOUT,
    )
    .map_err(|error| format!("docker exec: {error}"))?;
    let Some(output) = output else {
        return Ok(json!({ "timed_out": true }));
    };
    if !output.status.success() {
        return Err(format!(
            "docker exec failed with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr)
        ));
    }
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
