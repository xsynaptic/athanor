use std::error::Error;
use std::fs::{self, File};
use std::io::{BufWriter, Write};
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use serde_json::{Value, json};

use media_ingest::measure::musical;
use media_ingest::policy;

use crate::base_compare::{build_toolbox, groups};
use crate::corpus::{IMAGE, extension, members, unpack};
use crate::workspace_root;

const CONTAINER: &str = "media-ingest-measure";
const CONCURRENT_JOBS: usize = 4;
const LOUDNESS_TOLERANCE: f64 = 0.1;
// The integrated, LRA and peak keys ffmpeg attaches to its last frame carry three decimals; its Summary carries one
// True peak is judged against soxr at 16x in double
const ETHERLOOM_SCRIPT: &str = r#"
base="$1"; job="$2"
now() { date +%s.%N; }
t0=$(now)
ffmpeg -nostdin -nostats -hide_banner -i "$base" -af "ebur128=peak=sample+true:metadata=1,ametadata=mode=print:file=-" -f null - 2>/dev/null \
  | grep -E '^lavfi\.r128\.(I|LRA|sample_peak|true_peak)=' | tail -n 4
t1=$(now)
audiowaveform -i "$base" -o "$job/etherloom.dat" --output-format dat -z 256 -b 8 --amplitude-scale auto >/dev/null 2>&1
t2=$(now)
fpcalc -raw -signed -json -length 0 "$base" >"$job/etherloom-fingerprint.json" 2>"$job/etherloom-fingerprint.err"
t3=$(now)
ffmpeg -nostdin -v error -y -i "$base" -map_metadata -1 -ac 1 -ar 44100 -c:a pcm_s16le -f wav "$job/detect.wav"
keydetect "$job/detect.wav" | sed -n 's/.*"tonic":"\([^"]*\)","mode":"\([^"]*\)".*/key.tonic=\1\nkey.mode=\2/p'
soundstretch "$job/detect.wav" -bpm 2>&1 | sed -n 's/.*Detected BPM rate */soundstretch_bpm=/p'
rm -f "$job/detect.wav"
t4=$(now)
awk -v a="$t0" -v b="$t1" -v c="$t2" -v d="$t3" -v e="$t4" 'BEGIN { print "seconds.loudness=" b - a; print "seconds.peaks=" c - b; print "seconds.fingerprint=" d - c; print "seconds.musical=" e - d }'
ffmpeg -nostdin -nostats -i "$base" -af "aformat=sample_fmts=dbl,aresample=705600:resampler=soxr:precision=28:cutoff=0.995,aformat=sample_fmts=dbl,astats=measure_perchannel=none:measure_overall=Peak_level" -f null - 2>&1 \
  | sed -n 's/.*Peak level dB: */truth_true_peak_dbtp=/p' | tail -n 1
"#;
const OURS_SCRIPT: &str = r#"
/work/target/toolbox/release/media-ingest ingest "$1" --out "$2/ours" >/dev/null 2>"$2/ours.err"
echo "$?"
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
    let report = root.join("target/measure-compare");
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
        for (member, result) in compare_group(&root, group, &out)? {
            let row = json!({ "group": name, "member": member, "result": result });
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
    crate::corpus::status(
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
    let worker = root.join("../etherloom/services/worker");
    let script = root.join("xtask/scripts/etherloom-measures.ts");
    let indexed: Vec<(usize, &String)> = relative.iter().enumerate().collect();
    let mut rows = Vec::new();
    for chunk in indexed.chunks(CONCURRENT_JOBS) {
        let chunk_rows = thread::scope(|scope| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|(index, member)| {
                    scope.spawn(|| compare_member(*index, member, out, &worker, &script))
                })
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

type Failure = Box<dyn Error + Send + Sync>;

fn compare_member(index: usize, member: &str, out: &Path, worker: &Path, script: &Path) -> Value {
    try_compare_member(index, member, out, worker, script)
        .unwrap_or_else(|error| json!({ "error": error.to_string() }))
}

#[expect(
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "serde_json's Value index yields Null for a missing key and never panics; a prototype report"
)]
fn try_compare_member(
    index: usize,
    member: &str,
    out: &Path,
    worker: &Path,
    script: &Path,
) -> Result<Value, Failure> {
    let job = format!("/out/{index}");
    let host_job = out.join(index.to_string());
    fs::create_dir_all(&host_job)?;
    let ours_exit = exec(OURS_SCRIPT, &[&format!("/in/{member}"), &job])?;
    let manifest: Value = serde_json::from_slice(&fs::read(host_job.join("ours/manifest.json"))?)
        .unwrap_or(Value::Null);
    let measurements = manifest.get("measurements").cloned().unwrap_or(Value::Null);
    if measurements.is_null() {
        let errors = fs::read_to_string(host_job.join("ours.err")).unwrap_or_default();
        fs::remove_dir_all(&host_job)?;
        return Ok(json!({
            "ours_exit": ours_exit.trim(),
            "ours_errors": errors.chars().take(2000).collect::<String>(),
            "probe": manifest.get("probe"),
        }));
    }
    let base = format!("{job}/ours/base.flac");
    let mut theirs = serde_json::Map::new();
    for line in exec(ETHERLOOM_SCRIPT, &[&base, &job])?.lines() {
        let Some((key, value)) = line.split_once('=') else {
            continue;
        };
        let key = key.trim_start_matches("lavfi.r128.");
        match value.trim().parse::<f64>() {
            Ok(number) => theirs.insert(key.to_owned(), json!(number)),
            Err(_) => theirs.insert(key.to_owned(), json!(value.trim())),
        };
    }

    let channels = manifest
        .pointer("/probe/channels")
        .and_then(Value::as_u64)
        .unwrap_or(2);
    let node = Command::new("node")
        .arg(script)
        .arg(worker)
        .args([CONTAINER, base.as_str(), &channels.to_string()])
        .arg(host_job.join("etherloom-bands.bin"))
        .arg(host_job.join("ours/peaks.dat"))
        .output()?;
    if !node.status.success() {
        return Err(format!("node: {}", String::from_utf8_lossy(&node.stderr)).into());
    }
    let node: Value = serde_json::from_slice(&node.stdout)?;

    let same_bytes = |ours: &str, theirs: &str| -> Result<bool, Failure> {
        Ok(fs::read(host_job.join(ours))? == fs::read(host_job.join(theirs))?)
    };
    let peaks_identical = same_bytes("ours/peaks.dat", "etherloom.dat")?;
    let bands_identical = same_bytes("ours/bands.bin", "etherloom-bands.bin")?;
    let fingerprint_of = |name: &str| -> Option<Value> {
        let bytes = fs::read(host_job.join(name)).ok()?;
        serde_json::from_slice::<Value>(&bytes)
            .ok()?
            .get("fingerprint")
            .cloned()
    };
    let fingerprint_identical =
        fingerprint_of("ours/fingerprint.json") == fingerprint_of("etherloom-fingerprint.json");
    let overview_difference = measurements
        .pointer("/peaks/overview")
        .and_then(Value::as_array)
        .zip(node.get("overview").and_then(Value::as_array))
        .map(|(ours, theirs)| {
            ours.iter()
                .zip(theirs)
                .map(|(a, b)| (a.as_f64().unwrap_or(0.0) - b.as_f64().unwrap_or(0.0)).abs())
                .fold(0.0, f64::max)
        });

    let loudness = &measurements["loudness"];
    let linear_db = |key: &str| {
        theirs
            .get(key)
            .and_then(Value::as_f64)
            .map(|linear| 20.0 * linear.log10())
    };
    let delta = |ours: &Value, theirs: Option<f64>| {
        ours.as_f64()
            .zip(theirs)
            .map(|(ours, theirs)| ours - theirs)
    };
    let key_identical = measurements.pointer("/key/tonic") == theirs.get("key.tonic")
        && measurements.pointer("/key/mode") == theirs.get("key.mode");
    // Ours is Queen Mary's, folded; soundstretch's folded alike shows where the new detector moved the reading
    let bpm_difference = measurements
        .pointer("/bpm/bpm")
        .and_then(Value::as_f64)
        .zip(theirs.get("soundstretch_bpm").and_then(Value::as_f64))
        .map(|(ours, soundstretch)| {
            ours - musical::fold(soundstretch, policy::DEFAULT.analyzers.bpm_fold_low)
        });
    fs::remove_dir_all(&host_job)?;
    Ok(json!({
        "ours_exit": ours_exit.trim(),
        "key": measurements["key"],
        "key_identical": key_identical,
        "bpm": measurements["bpm"],
        "soundstretch_bpm": theirs.get("soundstretch_bpm"),
        "bpm_difference": bpm_difference,
        "loudness": {
            "ours": loudness,
            "ffmpeg": theirs,
            "integrated_delta": delta(&loudness["integrated_lufs"], theirs.get("I").and_then(Value::as_f64)),
            "range_delta": delta(&loudness["range_lu"], theirs.get("LRA").and_then(Value::as_f64)),
            "sample_peak_delta": delta(&loudness["sample_peak_dbfs"], linear_db("sample_peak")),
            "true_peak_delta": delta(&loudness["true_peak_dbtp"], theirs.get("truth_true_peak_dbtp").and_then(Value::as_f64)),
            "ffmpeg_true_peak_delta": delta(&loudness["true_peak_dbtp"], linear_db("true_peak")),
        },
        "clipping": measurements["clipping"],
        "peaks_identical": peaks_identical,
        "bands_identical": bands_identical,
        "fingerprint_identical": fingerprint_identical,
        "fingerprint": measurements["fingerprint"],
        "overview_max_difference": overview_difference,
        "warnings": measurements["warnings"],
        "decoded_frames": manifest.pointer("/probe/decoded_frames"),
        "sample_rate": manifest.pointer("/probe/sample_rate"),
        "ours_seconds": measurements["seconds"],
        "etherloom_seconds": {
            "loudness": theirs.get("seconds.loudness"),
            "peaks": theirs.get("seconds.peaks"),
            "fingerprint": theirs.get("seconds.fingerprint"),
            "musical": theirs.get("seconds.musical"),
            "bands": node.get("seconds"),
        },
    }))
}

fn exec(script: &str, args: &[&str]) -> Result<String, Failure> {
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

#[expect(
    clippy::indexing_slicing,
    reason = "serde_json's Value index yields Null for a missing key and never panics"
)]
fn summarize(rows: &[Value]) {
    let mut compared = 0;
    let mut failures = Vec::new();
    let mut bpm_moved = Vec::new();
    let mut worst = [0.0_f64; 4];
    let mut ours_seconds = 0.0;
    let mut etherloom_seconds = 0.0;
    let mut audio_seconds = 0.0;
    let keys = [
        "integrated_delta",
        "range_delta",
        "sample_peak_delta",
        "true_peak_delta",
    ];
    for row in rows {
        let result = &row["result"];
        let label = format!("{} / {}", row["group"], row["member"]);
        if result["loudness"].is_null() {
            failures.push(format!("{label}: not measured {result}"));
            continue;
        }
        compared += 1;
        for (slot, key) in worst.iter_mut().zip(keys) {
            let Some(delta) = result["loudness"][key].as_f64() else {
                continue;
            };
            *slot = slot.max(delta.abs());
            if delta.abs() > LOUDNESS_TOLERANCE {
                failures.push(format!("{label}: {key} {delta:+.3}"));
            }
        }
        if result["bpm_difference"]
            .as_f64()
            .is_none_or(|difference| difference.abs() > 1.0)
        {
            bpm_moved.push(format!(
                "{label}: ours {} soundstretch {}",
                result["bpm"]["bpm"], result["soundstretch_bpm"]
            ));
        }
        for key in [
            "peaks_identical",
            "bands_identical",
            "fingerprint_identical",
            "key_identical",
        ] {
            if result[key] != true {
                failures.push(format!("{label}: {key} false"));
            }
        }
        ours_seconds += result["ours_seconds"]["total"].as_f64().unwrap_or(0.0);
        etherloom_seconds += ["loudness", "peaks", "fingerprint", "musical", "bands"]
            .iter()
            .filter_map(|key| result["etherloom_seconds"][key].as_f64())
            .sum::<f64>();
        if let (Some(frames), Some(rate)) = (
            result["decoded_frames"].as_f64(),
            result["sample_rate"].as_f64(),
        ) {
            audio_seconds += frames / rate;
        }
    }
    for failure in &failures {
        eprintln!("  {failure}");
    }
    eprintln!(
        "xtask: {compared} of {} members measured, {} findings",
        rows.len(),
        failures.len()
    );
    eprintln!(
        "  BPM more than 1 off soundstretch's, both folded: {} of {compared}",
        bpm_moved.len()
    );
    for moved in &bpm_moved {
        eprintln!("    {moved}");
    }
    for (key, value) in keys.iter().zip(worst) {
        eprintln!("  worst {key}: {value:.3}");
    }
    let minutes = audio_seconds / 60.0;
    if minutes > 0.0 {
        eprintln!(
            "  measurements {:.2} s per minute of audio (in parallel), etherloom's tools {:.2} s (one after another), over {minutes:.1} min",
            ours_seconds / minutes,
            etherloom_seconds / minutes
        );
    }
}
