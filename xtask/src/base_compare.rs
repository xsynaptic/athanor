use std::error::Error;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use serde_json::{Value, json};
use symphonia::core::codecs::audio::AudioDecoderOptions;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;

use crate::corpus::{IMAGE, extension, members, status, unpack};
use crate::workspace_root;

const CONTAINER: &str = "media-ingest-base";
const REGISTRY_VOLUME: &str = "media-ingest-cargo-registry";
const CONCURRENT_JOBS: usize = 4;
// etherloom's deriveBase at 392a5ab10, argument for argument, including its astats peak pass
const ETHERLOOM_SCRIPT: &str = r#"
src="$1"; out="$2"
started=$(date +%s.%N)
probed=$(ffprobe -v error -select_streams a:0 -show_entries stream=codec_name,sample_rate -of csv=p=0 "$src")
codec=${probed%%,*}; rate=${probed##*,}
float='aformat=sample_fmts=flt,aresample=44100:resampler=soxr,aformat=sample_fmts=flt'
case "$codec" in pcm_f*) conform=1 ;; *) if [ "$rate" = 44100 ]; then conform=0; else conform=1; fi ;; esac
if [ "$conform" = 0 ]; then
  filter='aresample=resampler=soxr:dither_method=triangular'
else
  peak=$(ffmpeg -nostdin -nostats -i "$src" -map 0:a:0 -af "$float,astats=measure_perchannel=none:measure_overall=Peak_level" -f null - 2>&1 | sed -n 's/.*Peak level dB: *//p' | tail -n 1)
  gain=$(awk -v peak="$peak" 'BEGIN { if (peak != "-inf" && peak + 0 > 0) printf "volume=%sdB:precision=float,", -(peak + 0.1) }')
  filter="$float,${gain}aresample=osf=s16:dither_method=triangular"
fi
ffmpeg -nostdin -v error -y -i "$src" -map 0:a:0 -map_metadata -1 -af "$filter" -ar 44100 -sample_fmt s16 -c:a flac "$out"
echo "$?"
echo "$filter"
awk -v started="$started" -v ended="$(date +%s.%N)" 'BEGIN { print ended - started }'
"#;
// A second run of ours checks that the base is byte-reproducible
const OURS_SCRIPT: &str = r#"
bin=/work/target/toolbox/release/media-ingest
"$bin" ingest "$1" --out "$2/ours" >/dev/null 2>"$2/ours.err"
echo "$?"
if [ -e "$2/ours/base.flac" ]; then
  "$bin" ingest "$1" --out "$2/again" >/dev/null 2>&1
  if cmp -s "$2/ours/base.flac" "$2/again/base.flac"; then echo reproducible; else echo unreproducible; fi
else
  echo none
fi
"#;

pub(crate) fn run(directory: &str) -> bool {
    match try_run(directory) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("xtask: {error}");
            false
        }
    }
}

fn try_run(directory: &str) -> Result<(), Box<dyn Error>> {
    let directory = fs::canonicalize(directory)?;
    let root = fs::canonicalize(workspace_root())?;
    build_toolbox(&root)?;

    let report = root.join("target/base-compare");
    let work = report.join("work");
    let out = report.join("out");
    fs::create_dir_all(&report)?;
    let results_path = report.join("results.jsonl");
    let mut results = BufWriter::new(File::create(&results_path)?);
    let mut rows = Vec::new();
    for (name, entry) in groups(&directory)? {
        let unpacked = match extension(&entry).as_str() {
            "zip" | "rar" => Some(unpack(&entry, &work)?),
            _ => None,
        };
        let group = unpacked.as_deref().unwrap_or(&entry);
        eprintln!("xtask: {name}");
        for row in compare_group(&root, group, &out)? {
            let row = json!({ "group": name, "member": row.0, "result": row.1 });
            writeln!(results, "{row}")?;
            results.flush()?;
            rows.push(row);
        }
        if unpacked.is_some() {
            fs::remove_dir_all(&work)?;
        }
    }
    summarize(&rows);
    eprintln!("xtask: results in {}", results_path.display());
    Ok(())
}

// The image and a release build inside it, since the shipped binary runs against the pinned tools
pub(crate) fn build_toolbox(root: &Path) -> Result<(), Box<dyn Error>> {
    status(
        Command::new("docker")
            .args(["build", "--quiet", "--build-context"])
            .arg(format!("etherloom={}", root.join("../etherloom").display()))
            .args(["-t", IMAGE, "."])
            .current_dir(root)
            .stdout(Stdio::null()),
    )?;
    status(
        Command::new("docker")
            .args(["run", "--rm", "-v"])
            .arg(format!("{}:/work", root.display()))
            .args([
                "-v",
                &format!("{REGISTRY_VOLUME}:/usr/local/cargo/registry"),
            ])
            .args(["-e", "CARGO_TARGET_DIR=/work/target/toolbox", "-w", "/work"])
            .args([IMAGE, "cargo", "build", "--release", "--locked", "--quiet"])
            .args(["--package", "media-ingest"]),
    )?;
    Ok(())
}

// A directory of loose audio, such as target/fixtures, is one group
pub(crate) fn groups(directory: &Path) -> Result<Vec<(String, PathBuf)>, Box<dyn Error>> {
    let mut found = Vec::new();
    for entry in fs::read_dir(directory)? {
        let path = entry?.path();
        if path.is_dir() || matches!(extension(&path).as_str(), "zip" | "rar") {
            let name = path
                .file_name()
                .map_or_else(String::new, |name| name.to_string_lossy().into_owned());
            found.push((name, path));
        }
    }
    found.sort();
    if found.is_empty() {
        found.push((directory.display().to_string(), directory.to_path_buf()));
    }
    Ok(found)
}

fn compare_group(
    root: &Path,
    group: &Path,
    out: &Path,
) -> Result<Vec<(String, Value)>, Box<dyn Error>> {
    let relative: Vec<String> = members(group)?
        .iter()
        .map(|path| {
            path.strip_prefix(group)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned()
        })
        .collect();
    if out.exists() {
        fs::remove_dir_all(out)?;
    }
    fs::create_dir_all(out)?;
    remove_container();
    status(
        Command::new("docker")
            .args(["run", "-d", "--rm", "--name", CONTAINER])
            .arg("-v")
            .arg(format!("{}:/in:ro", group.display()))
            .arg("-v")
            .arg(format!("{}:/work:ro", root.display()))
            .arg("-v")
            .arg(format!("{}:/out", out.display()))
            .args([IMAGE, "sleep", "infinity"])
            .stdout(Stdio::null()),
    )?;
    let indexed: Vec<(usize, &String)> = relative.iter().enumerate().collect();
    let mut rows = Vec::new();
    for chunk in indexed.chunks(CONCURRENT_JOBS) {
        let chunk_rows = thread::scope(|scope| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|(index, member)| scope.spawn(move || compare_member(*index, member, out)))
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| json!({ "error": "comparison thread panicked" }))
                })
                .collect::<Vec<_>>()
        });
        for ((_, member), row) in chunk.iter().zip(chunk_rows) {
            rows.push(((*member).clone(), row));
        }
    }
    remove_container();
    fs::remove_dir_all(out)?;
    Ok(rows)
}

fn compare_member(index: usize, member: &str, out: &Path) -> Value {
    match try_compare_member(index, member, out) {
        Ok(row) => row,
        Err(error) => json!({ "error": error.to_string() }),
    }
}

fn try_compare_member(
    index: usize,
    member: &str,
    out: &Path,
) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let job = format!("/out/{index}");
    let host_job = out.join(index.to_string());
    fs::create_dir_all(&host_job)?;
    let input = format!("/in/{member}");

    let ours = exec(OURS_SCRIPT, &[&input, &job])?;
    let mut ours_lines = ours.lines();
    let ours_exit = ours_lines.next().unwrap_or_default().trim().to_owned();
    let reproducible = ours_lines.next().unwrap_or_default().trim().to_owned();
    let manifest = read_manifest(&host_job.join("ours/manifest.json"))?;
    let ours_errors = fs::read_to_string(host_job.join("ours.err")).unwrap_or_default();

    let etherloom = exec(
        ETHERLOOM_SCRIPT,
        &[&input, &format!("{job}/etherloom.flac")],
    )?;
    let mut etherloom_lines = etherloom.lines();
    let etherloom_exit = etherloom_lines.next().unwrap_or_default().trim().to_owned();
    let etherloom_filter = etherloom_lines.next().unwrap_or_default().trim().to_owned();
    let etherloom_seconds = etherloom_lines
        .next()
        .and_then(|line| line.trim().parse::<f64>().ok());

    let ours_base = host_job.join("ours/base.flac");
    let etherloom_base = host_job.join("etherloom.flac");
    let difference = if ours_base.exists() && etherloom_base.exists() {
        Some(difference(&ours_base, &etherloom_base)?)
    } else {
        None
    };
    fs::remove_dir_all(&host_job)?;
    Ok(json!({
        "ours_exit": ours_exit,
        "ours_errors": ours_errors.chars().take(2000).collect::<String>(),
        "reproducible": reproducible,
        "probe": manifest.get("probe"),
        "refusal": manifest.get("refusal"),
        "warnings": manifest.get("warnings"),
        "base": manifest.get("base"),
        "etherloom_exit": etherloom_exit,
        "etherloom_filter": etherloom_filter,
        "etherloom_seconds": etherloom_seconds,
        "difference": difference,
    }))
}

// Exits 70 and 75 write no manifest, so its absence is a row, not a failed comparison
pub(crate) fn read_manifest(path: &Path) -> Result<Value, Box<dyn Error + Send + Sync>> {
    match fs::read(path) {
        Ok(bytes) => Ok(serde_json::from_slice(&bytes)?),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(Value::Null),
        Err(error) => Err(error.into()),
    }
}

fn exec(script: &str, args: &[&str]) -> Result<String, Box<dyn Error + Send + Sync>> {
    let output = Command::new("docker")
        .args(["exec", CONTAINER, "sh", "-c", script, "sh"])
        .args(args)
        .output()?;
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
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

struct Decoded {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn symphonia::core::codecs::audio::AudioDecoder>,
    track_id: u32,
    pending: Vec<i32>,
    scratch: Vec<i32>,
    done: bool,
}

impl Decoded {
    fn open(path: &Path) -> Result<Self, Box<dyn Error + Send + Sync>> {
        let stream = MediaSourceStream::new(
            Box::new(File::open(path)?),
            MediaSourceStreamOptions::default(),
        );
        let format = symphonia::default::get_probe().probe(
            &Hint::new(),
            stream,
            FormatOptions::default(),
            MetadataOptions::default(),
        )?;
        let track = format
            .default_track(TrackType::Audio)
            .ok_or("no audio track")?;
        let track_id = track.id;
        let params = track
            .codec_params
            .as_ref()
            .and_then(|params| params.audio())
            .ok_or("no audio parameters")?
            .clone();
        let decoder = symphonia::default::get_codecs()
            .make_audio_decoder(&params, &AudioDecoderOptions::default().verify(true))?;
        Ok(Self {
            format,
            decoder,
            track_id,
            pending: Vec::new(),
            scratch: Vec::new(),
            done: false,
        })
    }

    fn fill(&mut self, wanted: usize) -> Result<(), Box<dyn Error + Send + Sync>> {
        while !self.done && self.pending.len() < wanted {
            let Some(packet) = self.format.next_packet()? else {
                self.done = true;
                break;
            };
            if packet.track_id != self.track_id {
                continue;
            }
            self.decoder
                .decode(&packet)?
                .copy_to_vec_interleaved(&mut self.scratch);
            self.pending
                .extend(self.scratch.iter().map(|sample| sample >> 16));
        }
        Ok(())
    }
}

// Streams both bases side by side, since a 5 h mix would hold gigabytes of samples
fn difference(ours: &Path, theirs: &Path) -> Result<Value, Box<dyn Error + Send + Sync>> {
    let mut left = Decoded::open(ours)?;
    let mut right = Decoded::open(theirs)?;
    let mut samples = 0_u64;
    let mut differing = 0_u64;
    let mut max_difference = 0_i32;
    let mut squared = 0.0_f64;
    loop {
        left.fill(1 << 16)?;
        right.fill(1 << 16)?;
        let common = left.pending.len().min(right.pending.len());
        if common == 0 {
            break;
        }
        for (a, b) in left.pending.iter().zip(&right.pending).take(common) {
            let delta = (a - b).abs();
            if delta != 0 {
                differing += 1;
                max_difference = max_difference.max(delta);
                squared += f64::from(delta) * f64::from(delta);
            }
        }
        samples += common as u64;
        left.pending.drain(..common);
        right.pending.drain(..common);
    }
    left.fill(usize::MAX)?;
    right.fill(usize::MAX)?;
    let rms = if samples == 0 {
        None
    } else {
        #[expect(
            clippy::cast_precision_loss,
            reason = "A report figure; sample counts stay far below 2^52"
        )]
        let rms = (squared / samples as f64).sqrt();
        Some(20.0 * (rms / 32_768.0).log10())
    };
    Ok(json!({
        "samples": samples,
        "ours_extra_samples": left.pending.len(),
        "theirs_extra_samples": right.pending.len(),
        "differing": differing,
        "max_lsb": max_difference,
        "rms_dbfs": rms,
    }))
}

fn verdict(result: &Value) -> &'static str {
    let Some(difference) = result.get("difference").filter(|value| !value.is_null()) else {
        if result
            .get("refusal")
            .is_some_and(|refusal| !refusal.is_null())
        {
            return "refused";
        }
        return "no_comparison";
    };
    let extra = difference["ours_extra_samples"] != 0 || difference["theirs_extra_samples"] != 0;
    if extra {
        return "length_mismatch";
    }
    if difference["differing"] == 0 {
        return "identical";
    }
    // Two independent runs of ffmpeg's TPDF land up to 3 LSB apart, at about -93 dBFS RMS
    let small = difference["max_lsb"].as_i64().is_some_and(|lsb| lsb <= 3);
    let quiet = difference["rms_dbfs"]
        .as_f64()
        .is_some_and(|rms| rms < -90.0);
    if small && quiet {
        return "within_dither";
    }
    "differs"
}

#[expect(
    clippy::indexing_slicing,
    reason = "serde_json's Value index yields Null for a missing key and never panics"
)]
fn ours_outcome(result: &Value) -> String {
    let refusal = &result["refusal"];
    if !refusal.is_null() {
        return format!("refused {} ({})", refusal["code"], refusal["detail"]);
    }
    if result["base"].is_null() {
        return format!("exited {} without a base", result["ours_exit"]);
    }
    format!("{} {}", result["base"]["filter"], result["warnings"])
}

#[expect(
    clippy::indexing_slicing,
    reason = "serde_json's Value index yields Null for a missing key and never panics"
)]
fn summarize(rows: &[Value]) {
    let mut counts: std::collections::BTreeMap<String, usize> = std::collections::BTreeMap::new();
    let mut ours_seconds = 0.0;
    let mut etherloom_seconds = 0.0;
    let mut audio_seconds = 0.0;
    for row in rows {
        let result = &row["result"];
        let verdict = verdict(result);
        let reproducible = result["reproducible"].as_str().unwrap_or("none");
        *counts
            .entry(format!("{verdict}, {reproducible}"))
            .or_default() += 1;
        ours_seconds += result["probe"]["decode_seconds"].as_f64().unwrap_or(0.0)
            + result["base"]["seconds"].as_f64().unwrap_or(0.0);
        etherloom_seconds += result["etherloom_seconds"].as_f64().unwrap_or(0.0);
        if let (Some(frames), Some(rate)) = (
            result["probe"]["decoded_frames"].as_f64(),
            result["probe"]["sample_rate"].as_f64(),
        ) {
            audio_seconds += frames / rate;
        }
        if verdict != "identical" || reproducible != "reproducible" {
            eprintln!(
                "  {verdict} ({reproducible}): {} / {}\n    ours {}\n    etherloom {}\n    difference {}",
                row["group"],
                row["member"],
                ours_outcome(result),
                result["etherloom_filter"],
                result["difference"],
            );
        }
    }
    eprintln!("xtask: {} members", rows.len());
    for (verdict, count) in &counts {
        eprintln!("  {verdict}: {count}");
    }
    eprintln!(
        "  ours {ours_seconds:.1} s (probe and base), etherloom {etherloom_seconds:.1} s, for {:.1} min of audio",
        audio_seconds / 60.0
    );
}
