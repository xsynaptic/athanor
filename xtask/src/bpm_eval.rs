use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use media_ingest::measure::musical;
use media_ingest::policy;
use serde_json::{Value, json};

use crate::corpus::{IMAGE, extension, members, status, unpack};
use crate::workspace_root;

const PARALLEL: usize = 6;
const TOLERANCE_BPM: f64 = 1.0;
const SAMPLE_RATE: u32 = 44_100;
const DOWNTEMPO_STYLES: &[&str] = &["ambient", "chillout", "downtempo", "psy-dub"];
// soundstretch is etherloom's detector today, kept as the baseline
const DETECTORS: &[&str] = &["qm-beats", "soundstretch"];

// The analyzers' input: mono (L+R)/2 at 44.1 kHz, 16-bit, as etherloom feeds soundstretch and keydetect
const TOOLBOX_SCRIPT: &str = r#"
set -eu
job() {
  number="${1%%	*}"; source="${1#*	}"
  wav="/wav/$number.wav"
  if [ -n "$source" ]; then
    ffmpeg -nostdin -v error -y -i "/in/$source" -af 'pan=mono|c0=0.5*c0+0.5*c1' -ar 44100 -c:a pcm_s16le "$wav"
  fi
  TIMEFORMAT=%U
  { time soundstretch "$wav" -bpm >"$wav.soundstretch" 2>&1; } 2>"$wav.soundstretch.cpu"
  { time qm-beats "$wav" >"$wav.qm-beats"; } 2>"$wav.qm-beats.cpu"
}
export -f job
xargs -d '\n' -P "$1" -I{} bash -c 'job "$1"' _ {} </wav/jobs.tsv
"#;

struct Release {
    archive: PathBuf,
    slug: String,
    styles: Vec<String>,
    tracks: Vec<(String, Option<f64>)>,
}

pub(crate) fn run() -> bool {
    match try_run() {
        Ok(()) => true,
        Err(error) => {
            eprintln!("xtask: {error}");
            false
        }
    }
}

fn try_run() -> Result<(), Box<dyn Error>> {
    let root = fs::canonicalize(workspace_root())?;
    let eval = root.join("target/bpm-eval");
    let results = eval.join("results");
    fs::create_dir_all(&results)?;
    status(
        Command::new("docker")
            .args(["build", "--quiet", "--build-context"])
            .arg(format!("etherloom={}", root.join("../etherloom").display()))
            .args(["-t", IMAGE, "."])
            .current_dir(&root)
            .stdout(Stdio::null()),
    )?;

    let synthetic_path = results.join("synthetic.json");
    if !synthetic_path.exists() {
        eprintln!("xtask: synthetic beat patterns");
        let rows = evaluate_synthetic(&eval)?;
        fs::write(&synthetic_path, serde_json::to_vec_pretty(&rows)?)?;
    }
    for release in ground_truth(&root)? {
        let path = results.join(format!("{}.json", release.slug));
        if path.exists() {
            continue;
        }
        eprintln!("xtask: {}", release.slug);
        let rows = evaluate_release(&eval, &release)?;
        fs::write(&path, serde_json::to_vec_pretty(&rows)?)?;
    }

    let mut report = String::new();
    report_synthetic(&mut report, &read_rows(&synthetic_path)?)?;
    let mut real = Vec::new();
    for entry in fs::read_dir(&results)? {
        let path = entry?.path();
        if path != synthetic_path {
            real.extend(read_rows(&path)?);
        }
    }
    report_real(&mut report, &real)?;
    let report_path = eval.join("report.txt");
    fs::write(&report_path, &report)?;
    eprint!("{report}");
    eprintln!("xtask: report in {}", report_path.display());
    Ok(())
}

fn read_rows(path: &Path) -> Result<Vec<Value>, Box<dyn Error>> {
    match serde_json::from_slice(&fs::read(path)?)? {
        Value::Array(rows) => Ok(rows),
        Value::Null | Value::Bool(_) | Value::Number(_) | Value::String(_) | Value::Object(_) => {
            Err(format!("{}: not an array", path.display()).into())
        }
    }
}

// Curator BPMs come from etherloom's legacy extract, which parseBpm wrote; a single-member archive is a mix and is skipped
fn ground_truth(root: &Path) -> Result<Vec<Release>, Box<dyn Error>> {
    let seed = root.join("../etherloom/seed");
    let archives: Vec<String> = fs::read_dir(seed.join("releases"))?
        .filter_map(Result::ok)
        .map(|entry| entry.file_name().to_string_lossy().into_owned())
        .filter(|name| matches!(extension(Path::new(name)).as_str(), "zip" | "rar"))
        .collect();
    let mut releases = Vec::new();
    let mut posts: Vec<PathBuf> = fs::read_dir(seed.join("legacy/extract/posts"))?
        .filter_map(|entry| entry.ok().map(|entry| entry.path()))
        .collect();
    posts.sort();
    for post in posts {
        let value: Value = serde_json::from_slice(&fs::read(&post)?)?;
        let Some(archive) = value
            .pointer("/sidecar/downloadUrls")
            .and_then(Value::as_object)
            .into_iter()
            .flat_map(|urls| urls.values())
            .filter_map(Value::as_str)
            .map(|url| percent_decode(url.rsplit('/').next().unwrap_or_default()))
            .find(|name| archives.contains(name))
        else {
            continue;
        };
        let tracks: Vec<&Value> = value
            .pointer("/spec/trackGroups")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|group| group.get("tracks").and_then(Value::as_array))
            .flatten()
            .collect();
        if tracks.iter().all(|track| track.get("bpm").is_none()) {
            continue;
        }
        let mut styles: Vec<(i64, String)> = tracks
            .first()
            .and_then(|track| track.get("styles"))
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|style| {
                Some((
                    style.get("weight")?.as_i64()?,
                    style.get("styleSlug")?.as_str()?.to_owned(),
                ))
            })
            .collect();
        styles.sort_by_key(|style| std::cmp::Reverse(style.0));
        releases.push(Release {
            archive: seed.join("releases").join(&archive),
            slug: archive
                .rsplit_once('.')
                .map_or(archive.as_str(), |(stem, _)| stem)
                .to_owned(),
            styles: styles.into_iter().map(|(_, slug)| slug).collect(),
            tracks: tracks
                .iter()
                .map(|track| {
                    (
                        track
                            .get("title")
                            .and_then(Value::as_str)
                            .unwrap_or_default()
                            .to_owned(),
                        track.get("bpm").and_then(Value::as_f64),
                    )
                })
                .collect(),
        });
    }
    Ok(releases)
}

fn percent_decode(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while let Some(&byte) = bytes.get(index) {
        let hex = bytes
            .get(index + 1..index + 3)
            .and_then(|pair| std::str::from_utf8(pair).ok())
            .and_then(|pair| u8::from_str_radix(pair, 16).ok());
        if let (b'%', Some(decoded)) = (byte, hex) {
            out.push(decoded);
            index += 3;
        } else {
            out.push(byte);
            index += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn normalized(text: &str) -> String {
    text.chars()
        .filter(char::is_ascii_alphanumeric)
        .map(|character| character.to_ascii_lowercase())
        .collect()
}

fn genre(styles: &[String]) -> &'static str {
    match styles.first() {
        None => "unstyled",
        Some(style) if DOWNTEMPO_STYLES.contains(&style.as_str()) => "downtempo",
        Some(_) => "dance",
    }
}

fn evaluate_release(eval: &Path, release: &Release) -> Result<Vec<Value>, Box<dyn Error>> {
    let work = eval.join("work");
    let wav = eval.join("wav");
    let unpacked = unpack(&release.archive, &work)?;
    reset(&wav)?;
    let mut jobs = String::new();
    let mut matched = Vec::new();
    for member in members(&unpacked)? {
        let relative = member
            .strip_prefix(&unpacked)?
            .to_string_lossy()
            .into_owned();
        let file_name = member
            .file_name()
            .map_or_default(|name| name.to_string_lossy().into_owned());
        let Some(number) = file_name
            .split(' ')
            .next()
            .and_then(|digits| digits.parse::<usize>().ok())
        else {
            continue;
        };
        let Some((title, truth)) = number
            .checked_sub(1)
            .and_then(|index| release.tracks.get(index))
        else {
            continue;
        };
        let head: String = normalized(title).chars().take(5).collect();
        if !normalized(&file_name).contains(&head) {
            eprintln!("xtask:   {file_name} does not match track {number} \"{title}\"; skipped");
            continue;
        }
        let Some(truth) = truth else {
            continue;
        };
        writeln!(jobs, "{number:02}\t{relative}")?;
        matched.push((format!("{number:02}"), title.clone(), *truth));
    }
    if matched.is_empty() {
        fs::remove_dir_all(&work)?;
        return Ok(Vec::new());
    }
    fs::write(wav.join("jobs.tsv"), &jobs)?;
    run_detectors(&wav, Some(&unpacked))?;
    let genre = genre(&release.styles);
    let rows = matched
        .into_iter()
        .map(|(number, title, truth)| {
            let mut row = collect(&wav, &number)?;
            if let Value::Object(fields) = &mut row {
                fields.insert("release".into(), json!(release.slug));
                fields.insert("title".into(), json!(title));
                fields.insert("truth".into(), json!(truth));
                fields.insert("genre".into(), json!(genre));
                fields.insert("styles".into(), json!(release.styles));
            }
            Ok(row)
        })
        .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
    fs::remove_dir_all(&wav)?;
    fs::remove_dir_all(&work)?;
    Ok(rows)
}

fn evaluate_synthetic(eval: &Path) -> Result<Vec<Value>, Box<dyn Error>> {
    let wav = eval.join("wav");
    reset(&wav)?;
    let patterns = fixture_gen::beat_patterns();
    let mut jobs = String::new();
    for pattern in &patterns {
        fs::write(
            wav.join(format!("{}.wav", pattern.name)),
            fixture_gen::wav_s16(&pattern.signal(SAMPLE_RATE))
                .map_err(|error| error.to_string())?,
        )?;
        writeln!(jobs, "{}\t", pattern.name)?;
    }
    fs::write(wav.join("jobs.tsv"), &jobs)?;
    run_detectors(&wav, None)?;
    let rows = patterns
        .iter()
        .map(|pattern| {
            let mut row = collect(&wav, &pattern.name)?;
            if let Value::Object(fields) = &mut row {
                fields.insert("title".into(), json!(pattern.name));
                fields.insert("truth".into(), json!(pattern.mean_bpm()));
                fields.insert("start_bpm".into(), json!(pattern.start_bpm));
                fields.insert("end_bpm".into(), json!(pattern.end_bpm));
            }
            Ok(row)
        })
        .collect::<Result<Vec<_>, Box<dyn Error>>>()?;
    fs::remove_dir_all(&wav)?;
    Ok(rows)
}

fn reset(directory: &Path) -> Result<(), Box<dyn Error>> {
    if directory.exists() {
        fs::remove_dir_all(directory)?;
    }
    fs::create_dir_all(directory)?;
    Ok(())
}

fn run_detectors(wav: &Path, input: Option<&Path>) -> Result<(), Box<dyn Error>> {
    let mut toolbox = Command::new("docker");
    toolbox.args(["run", "--rm", "-v"]);
    toolbox.arg(format!("{}:/wav", wav.display()));
    if let Some(input) = input {
        toolbox.arg("-v").arg(format!("{}:/in:ro", input.display()));
    }
    status(toolbox.args([
        IMAGE,
        "bash",
        "-c",
        TOOLBOX_SCRIPT,
        "_",
        &PARALLEL.to_string(),
    ]))
}

fn collect(wav: &Path, name: &str) -> Result<Value, Box<dyn Error>> {
    let file = wav.join(format!("{name}.wav"));
    let text = |suffix: &str| fs::read_to_string(format!("{}.{suffix}", file.display()));
    let cpu = |suffix: &str| -> Option<f64> {
        text(&format!("{suffix}.cpu"))
            .ok()?
            .lines()
            .next_back()?
            .trim()
            .parse()
            .ok()
    };
    #[expect(
        clippy::cast_precision_loss,
        reason = "A WAV's byte count stays far below 2^52"
    )]
    let minutes =
        fs::metadata(&file)?.len().saturating_sub(44) as f64 / 2.0 / f64::from(SAMPLE_RATE) / 60.0;
    let soundstretch = text("soundstretch")?
        .lines()
        .find_map(|line| line.split("Detected BPM rate").nth(1))
        .and_then(|value| value.trim().parse::<f64>().ok());
    let beats: Vec<f64> = text("qm-beats")?
        .lines()
        .filter_map(|line| line.trim().parse().ok())
        .collect();
    Ok(json!({
        "name": name,
        "minutes": minutes,
        "soundstretch": { "bpm": soundstretch, "cpu_seconds": cpu("soundstretch") },
        "qm-beats": { "beats": beats, "cpu_seconds": cpu("qm-beats") },
    }))
}

struct Estimate {
    bpm: Option<f64>,
    cpu_seconds: Option<f64>,
    stability: Option<musical::Stability>,
}

// The tool's own reduction, so the scores are of what ships
fn estimate(row: &Value, detector: &str) -> Estimate {
    let fields = row.get(detector);
    let cpu_seconds = fields
        .and_then(|fields| fields.get("cpu_seconds"))
        .and_then(Value::as_f64);
    if detector != "qm-beats" {
        return Estimate {
            bpm: fields
                .and_then(|fields| fields.get("bpm"))
                .and_then(Value::as_f64),
            cpu_seconds,
            stability: None,
        };
    }
    let beats: Vec<f64> = fields
        .and_then(|fields| fields.get("beats"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_f64)
        .collect();
    let tempo = musical::tempo(&beats);
    Estimate {
        bpm: tempo.map(|tempo| tempo.bpm),
        cpu_seconds,
        stability: tempo.map(|tempo| tempo.stability),
    }
}

fn hit(estimate: f64, truth: f64) -> bool {
    (estimate - truth).abs() <= TOLERANCE_BPM
}

fn folded(estimate: f64) -> f64 {
    musical::fold(estimate, policy::DEFAULT.analyzers.bpm_fold_low)
}

fn one_click(estimate: f64, truth: f64) -> bool {
    let folded = folded(estimate);
    [folded / 2.0, folded, folded * 2.0]
        .iter()
        .any(|candidate| hit(*candidate, truth))
}

fn truth_of(row: &Value) -> f64 {
    row.get("truth").and_then(Value::as_f64).unwrap_or(f64::NAN)
}

fn text_of<'a>(row: &'a Value, key: &str) -> &'a str {
    row.get(key).and_then(Value::as_str).unwrap_or_default()
}

fn report_synthetic(report: &mut String, rows: &[Value]) -> Result<(), Box<dyn Error>> {
    writeln!(
        report,
        "\n== Synthetic beat patterns: folded estimate and error against the mean tempo, folded alike"
    )?;
    write!(report, "{:<30} {:>9}", "pattern", "truth")?;
    for detector in DETECTORS {
        write!(report, " {detector:>17}")?;
    }
    writeln!(report, "   qm-beats spread / drift / inliers")?;
    for row in rows {
        let truth = folded(truth_of(row));
        write!(report, "{:<30} {truth:>9.3}", text_of(row, "title"))?;
        for detector in DETECTORS {
            match estimate(row, detector).bpm.map(folded) {
                Some(bpm) => write!(report, " {bpm:>9.3} {:>+7.3}", bpm - truth)?,
                None => write!(report, " {:>17}", "none")?,
            }
        }
        if let Some(stability) = estimate(row, "qm-beats").stability {
            write!(
                report,
                "   {:.3} / {:+.3} / {:.2}",
                stability.window_spread_bpm, stability.drift_bpm, stability.inlier_share
            )?;
        }
        writeln!(report)?;
    }
    Ok(())
}

fn report_real(report: &mut String, rows: &[Value]) -> Result<(), Box<dyn Error>> {
    let total = rows.len();
    let low = policy::DEFAULT.analyzers.bpm_fold_low;
    writeln!(
        report,
        "\n== Seed tracks against curator BPMs, within ±{TOLERANCE_BPM} BPM ({total} tracks), folded into [{low}, {})",
        low * 2.0
    )?;
    writeln!(
        report,
        "{:<14} {:>8} {:>8} {:>10} {:>10} {:>6} {:>10}",
        "detector", "raw", "folded", "one click", "downtempo", "none", "cpu s/min"
    )?;
    for detector in DETECTORS {
        let mut raw = 0;
        let mut fold_hits = 0;
        let mut clicks = 0;
        let mut downtempo = 0;
        let mut none = 0;
        let mut cpu = 0.0;
        let mut minutes = 0.0;
        for row in rows {
            let truth = truth_of(row);
            let estimate = estimate(row, detector);
            if let Some(seconds) = estimate.cpu_seconds {
                cpu += seconds;
                minutes += row.get("minutes").and_then(Value::as_f64).unwrap_or(0.0);
            }
            let Some(bpm) = estimate.bpm else {
                none += 1;
                continue;
            };
            raw += usize::from(hit(bpm, truth));
            fold_hits += usize::from(hit(folded(bpm), truth));
            clicks += usize::from(one_click(bpm, truth));
            downtempo += usize::from(text_of(row, "genre") == "downtempo" && one_click(bpm, truth));
        }
        let downtempo_total = rows
            .iter()
            .filter(|row| text_of(row, "genre") == "downtempo")
            .count();
        writeln!(
            report,
            "{detector:<14} {raw:>4}/{total:<3} {fold_hits:>4}/{total:<3} {clicks:>6}/{total:<3} {downtempo:>6}/{downtempo_total:<3} {none:>6} {:>10.3}",
            if minutes > 0.0 {
                cpu / minutes
            } else {
                f64::NAN
            }
        )?;
    }

    writeln!(
        report,
        "\n-- Every track: curator, then each detector folded (* off by more than ±{TOLERANCE_BPM}), then qm-beats stability"
    )?;
    let mut sorted: Vec<&Value> = rows.iter().collect();
    sorted.sort_by(|left, right| {
        (text_of(left, "release"), text_of(left, "name"))
            .cmp(&(text_of(right, "release"), text_of(right, "name")))
    });
    for row in sorted {
        let release: String = text_of(row, "release").chars().take(28).collect();
        let title: String = text_of(row, "title").chars().take(26).collect();
        write!(
            report,
            "{release:<28} {:>2} {title:<26} {:>5} {:<9}",
            text_of(row, "name"),
            truth_of(row),
            text_of(row, "genre")
        )?;
        for detector in DETECTORS {
            let estimate = estimate(row, detector);
            match estimate.bpm.map(folded) {
                Some(bpm) if hit(bpm, truth_of(row)) => write!(report, " {bpm:>8.3} ")?,
                Some(bpm) => write!(report, " {bpm:>8.3}*")?,
                None => write!(report, " {:>8}*", "none")?,
            }
        }
        if let Some(stability) = estimate(row, "qm-beats").stability {
            write!(
                report,
                "  {:.2} / {:+.2} / {:.2}",
                stability.window_spread_bpm, stability.drift_bpm, stability.inlier_share
            )?;
        }
        writeln!(report)?;
    }
    Ok(())
}
