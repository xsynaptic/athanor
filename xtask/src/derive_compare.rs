#![expect(
    clippy::indexing_slicing,
    clippy::cast_precision_loss,
    reason = "serde_json's Value index yields Null for a missing key and never panics; frame counts stay far below 2^52; a prototype report"
)]

use std::error::Error;
use std::fs::{self, File};
use std::io::{BufReader, BufWriter, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread;

use serde_json::{Value, json};

use media_ingest::album;
use media_ingest::measure::loudness::{Meter, Reading};

use crate::base_compare::{build_toolbox, groups};
use crate::corpus::{IMAGE, extension, members, status, unpack};
use crate::workspace_root;

const CONTAINER: &str = "media-ingest-derive";
const CONCURRENT_JOBS: usize = 4;
const BASE_RATE: u32 = 44_100;
const INGEST_SCRIPT: &str = r#"
mkdir -p "$2" && /work/target/toolbox/release/media-ingest ingest "$1" --out "$2/ours" >/dev/null 2>"$2/ours.err"
echo "$?"
"#;
const CONCAT_LOUDNESS_SCRIPT: &str = r#"
ffmpeg -nostdin -nostats -hide_banner -f concat -safe 0 -i /out/concat.txt -af "ebur128=metadata=1,ametadata=mode=print:file=-" -f null - 2>/dev/null \
  | grep -E '^lavfi\.r128\.(I|LRA)=' | tail -n 2
"#;
const DERIVE_SCRIPT: &str = r#"
/work/target/toolbox/release/media-ingest derive "$1/ours/base.flac" --job "$1/job.json" --out "$1/derived" >/dev/null 2>"$1/derived.err"
echo "$?"
"#;
// etherloom's MP3 recipe on the same base, compared over our length since its header can claim up to 46 samples more
// Compared as f32, the decoder's own output; ffmpeg's s16 conversion rounds a buffer's tail apart from its NEON bulk
const VERIFY_SCRIPT: &str = r#"
j="$1"; b=/work/target/toolbox/release/media-ingest
for f in "$j/ours/base.flac" "$j/derived/download.flac" "$j/derived/download.aiff"; do
  "$b" probe "$f" --out "$j/probed" >/dev/null 2>&1
  sed -n 's/.*"decoded_frames":\([0-9]*\).*"pcm_sha256":"\([0-9a-f]*\)".*/pcm=\1 \2/p' "$j/probed/manifest.json"
done
echo "mp3_bytes=$(ffmpeg -nostdin -v error -i "$j/derived/download.mp3" -f s16le - | wc -c)"
ffmpeg -nostdin -v error -y -i "$j/ours/base.flac" -c:a libmp3lame -b:a 320k -id3v2_version 3 "$j/etherloom.mp3"
n=$(ffmpeg -nostdin -v error -i "$j/derived/download.mp3" -f f32le - | wc -c)
echo "ours_mp3=$(ffmpeg -nostdin -v error -i "$j/derived/download.mp3" -f f32le - | sha256sum | cut -c1-64)"
echo "etherloom_mp3=$(ffmpeg -nostdin -v error -i "$j/etherloom.mp3" -f f32le - | head -c "$n" | sha256sum | cut -c1-64)"
echo "etherloom_mp3_bytes=$(ffmpeg -nostdin -v error -i "$j/etherloom.mp3" -f s16le - | wc -c)"
for f in flac aiff mp3; do echo "tags.$f=$(ffprobe -v error -show_entries format_tags:stream_disposition=attached_pic -of json "$j/derived/download.$f" | tr -d '\n')"; done
"#;

type Failure = Box<dyn Error + Send + Sync>;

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
    let report = root.join("target/derive-compare");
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
        let row = compare_group(&root, &name, group, &out)
            .unwrap_or_else(|error| json!({ "error": error.to_string() }));
        let row = json!({ "group": name, "result": row });
        writeln!(results, "{row}")?;
        results.flush()?;
        rows.push(row);
        if unpacked.is_some() {
            fs::remove_dir_all(&work)?;
        }
    }
    summarize(&rows);
    eprintln!("xtask: results in {}", results_path.display());
    Ok(())
}

struct Track {
    index: usize,
    member: String,
    manifest: Value,
}

fn compare_group(root: &Path, name: &str, group: &Path, out: &Path) -> Result<Value, Failure> {
    let relative: Vec<String> = members(group)
        .map_err(|error| error.to_string())?
        .iter()
        .filter(|path| !matches!(extension(path).as_str(), "rtf" | "doc" | "mov" | "mp4"))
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
    )
    .map_err(|error| error.to_string())?;
    let result = compare_release(name, group, &relative, out);
    remove_container();
    fs::remove_dir_all(out)?;
    result
}

fn compare_release(
    name: &str,
    group: &Path,
    relative: &[String],
    out: &Path,
) -> Result<Value, Failure> {
    let indexed: Vec<(usize, &String)> = relative.iter().enumerate().collect();
    let mut tracks = Vec::new();
    let mut refused = Vec::new();
    for chunk in indexed.chunks(CONCURRENT_JOBS) {
        let ingested = parallel(chunk, |(index, member)| ingest(*index, member, out));
        for ((_, member), track) in chunk.iter().zip(ingested) {
            match track? {
                Some(track) => tracks.push(track),
                None => refused.push((*member).clone()),
            }
        }
    }
    if tracks.is_empty() {
        return Err("no track ingested".into());
    }

    let loudness: Vec<album::TrackLoudness> = tracks
        .iter()
        .map(|track| album::read_manifest(&ingest_manifest(out, track.index)))
        .collect::<Result<_, _>>()?;
    let merged = album::album(&loudness);

    let concat = tracks
        .iter()
        .map(|track| format!("file '/out/{}/ours/base.flac'\n", track.index))
        .collect::<Vec<_>>()
        .concat();
    fs::write(out.join("concat.txt"), concat)?;
    let channels: Vec<u64> = tracks
        .iter()
        .map(|track| track.manifest["probe"]["channels"].as_u64().unwrap_or(0))
        .collect();
    let same_channels = channels.windows(2).all(|pair| pair.first() == pair.last());
    let (ffmpeg_concat, joined) = if same_channels {
        let ffmpeg = r128_values(&exec(CONCAT_LOUDNESS_SCRIPT, &[])?);
        let joined = joined_loudness(usize::try_from(channels.first().copied().unwrap_or(2))?)?;
        (ffmpeg, Some(joined))
    } else {
        (json!(null), None)
    };

    let cover = prepare_cover(group, out)?;
    let total = tracks.len();
    let album_loudness = json!({
        "integrated_lufs": merged.integrated_lufs.value(),
        "true_peak_dbtp": merged.true_peak_dbtp.value(),
    });
    for (position, track) in tracks.iter().enumerate() {
        let loudness = &track.manifest["measurements"]["loudness"];
        let job = json!({
            "tags": {
                "title": Path::new(&track.member).file_stem().map(|stem| stem.to_string_lossy().into_owned()),
                "artist": "Various Artists",
                "album": name,
                "track_number": position + 1,
                "track_total": total,
                "date": "2012-05-01",
                "genre": "Psytrance",
                "label": "Ektoplazm",
                "catalog_number": "EKT-TEST",
                "url": "https://ektoplazm.com/",
            },
            "track_loudness": {
                "integrated_lufs": loudness["integrated_lufs"].as_f64(),
                "true_peak_dbtp": loudness["true_peak_dbtp"].as_f64(),
            },
            "album_loudness": album_loudness,
            "cover": cover,
        });
        fs::write(
            out.join(track.index.to_string()).join("job.json"),
            serde_json::to_vec(&job)?,
        )?;
    }
    let jobs: Vec<&Track> = tracks.iter().collect();
    let mut checks = Vec::new();
    for chunk in jobs.chunks(CONCURRENT_JOBS) {
        for check in parallel(chunk, |track| derive_and_verify(track, out)) {
            checks.push(check.unwrap_or_else(|error| json!({ "error": error.to_string() })));
        }
    }

    let delta = |left: Option<f64>, right: Option<f64>| match (left, right) {
        (Some(left), Some(right)) => json!(left - right),
        (Some(_) | None, _) => json!(null),
    };
    let joined_i = joined.as_ref().and_then(|joined| joined.0.value());
    let joined_lra = joined.as_ref().and_then(|joined| joined.1.value());
    Ok(json!({
        "tracks": tracks.len(),
        "refused": refused,
        "album": merged,
        "joined": { "integrated_lufs": joined_i, "range_lu": joined_lra },
        "ffmpeg_concat": ffmpeg_concat,
        "merged_minus_joined": {
            "integrated": delta(merged.integrated_lufs.value(), joined_i),
            "range": delta(merged.range_lu.value(), joined_lra),
        },
        "merged_minus_ffmpeg": {
            "integrated": delta(merged.integrated_lufs.value(), ffmpeg_concat["I"].as_f64()),
            "range": delta(merged.range_lu.value(), ffmpeg_concat["LRA"].as_f64()),
        },
        "checks": checks,
    }))
}

fn parallel<T: Sync, R: Send>(items: &[T], work: impl Fn(&T) -> R + Sync) -> Vec<R> {
    thread::scope(|scope| {
        let handles: Vec<_> = items
            .iter()
            .map(|item| scope.spawn(|| work(item)))
            .collect();
        handles
            .into_iter()
            .map(|handle| {
                handle
                    .join()
                    .unwrap_or_else(|payload| std::panic::resume_unwind(payload))
            })
            .collect()
    })
}

fn ingest_manifest(out: &Path, index: usize) -> PathBuf {
    out.join(index.to_string()).join("ours/manifest.json")
}

fn ingest(index: usize, member: &str, out: &Path) -> Result<Option<Track>, Failure> {
    let job = format!("/out/{index}");
    let exit = exec(INGEST_SCRIPT, &[&format!("/in/{member}"), &job])?;
    let manifest_path = ingest_manifest(out, index);
    if exit.trim() == "65" {
        return Ok(None);
    }
    if exit.trim() != "0" {
        let errors =
            fs::read_to_string(out.join(index.to_string()).join("ours.err")).unwrap_or_default();
        return Err(format!("ingest of {member} exited {}: {errors}", exit.trim()).into());
    }
    let manifest: Value = serde_json::from_slice(&fs::read(manifest_path)?)?;
    Ok(Some(Track {
        index,
        member: member.to_owned(),
        manifest,
    }))
}

// Our own meter over the joined bases, so any difference from the merge is the blocks straddling track boundaries
fn joined_loudness(channels: usize) -> Result<(Reading, Reading), Failure> {
    let mut child = Command::new("docker")
        .args(["exec", CONTAINER, "ffmpeg", "-nostdin", "-v", "error"])
        .args(["-f", "concat", "-safe", "0", "-i", "/out/concat.txt"])
        .args(["-f", "f64le", "pipe:1"])
        .stdout(Stdio::piped())
        .spawn()?;
    let stdout = child.stdout.take().ok_or("no stdout")?;
    let mut reader = BufReader::with_capacity(1 << 20, stdout);
    let mut meter = Meter::new(channels, BASE_RATE)?;
    let mut bytes = vec![0_u8; 8 * channels * 4410];
    let mut samples: Vec<f64> = Vec::new();
    loop {
        let mut filled = 0;
        while filled < bytes.len() {
            let read = reader.read(bytes.get_mut(filled..).unwrap_or_default())?;
            if read == 0 {
                break;
            }
            filled += read;
        }
        if filled == 0 {
            break;
        }
        samples.clear();
        samples.extend(
            bytes
                .get(..filled)
                .unwrap_or_default()
                .as_chunks::<8>()
                .0
                .iter()
                .map(|sample| f64::from_le_bytes(*sample)),
        );
        meter.add(&samples)?;
        if filled < bytes.len() {
            break;
        }
    }
    if !child.wait()?.success() {
        return Err("ffmpeg concat decode failed".into());
    }
    let loudness = meter.finish(Reading::Absent("not measured"), String::new());
    Ok((loudness.integrated_lufs, loudness.range_lu))
}

fn r128_values(log: &str) -> Value {
    let mut values = serde_json::Map::new();
    for line in log.lines() {
        if let Some((key, value)) = line
            .strip_prefix("lavfi.r128.")
            .and_then(|line| line.split_once('='))
            && let Ok(value) = value.trim().parse::<f64>()
        {
            values.insert(key.to_owned(), json!(value));
        }
    }
    Value::Object(values)
}

// The release's own artwork when it has one, else a plain square
fn prepare_cover(group: &Path, out: &Path) -> Result<Value, Failure> {
    let found: Option<PathBuf> = members(group)
        .map_err(|error| error.to_string())?
        .into_iter()
        .chain(
            fs::read_dir(group)?
                .filter_map(Result::ok)
                .map(|entry| entry.path()),
        )
        .filter(|path| matches!(extension(path).as_str(), "jpg" | "jpeg"))
        .filter(|path| fs::metadata(path).is_ok_and(|metadata| metadata.len() < 8 << 20))
        .max_by_key(|path| fs::metadata(path).map_or(0, |metadata| metadata.len()));
    if let Some(found) = found {
        fs::copy(found, out.join("cover.jpg"))?;
    } else {
        exec(
            "ffmpeg -nostdin -v error -f lavfi -i color=c=teal:s=1400x1400 -frames:v 1 -y /out/cover.jpg",
            &[],
        )?;
    }
    let size = exec(
        "ffprobe -v error -select_streams v:0 -show_entries stream=width,height -of csv=p=0 /out/cover.jpg",
        &[],
    )?;
    let mut dimensions = size
        .trim()
        .split(',')
        .filter_map(|part| part.parse::<u32>().ok());
    let (Some(width), Some(height)) = (dimensions.next(), dimensions.next()) else {
        return Err(format!("cover size unreadable: {size}").into());
    };
    Ok(json!({ "path": "/out/cover.jpg", "width": width, "height": height }))
}

fn derive_and_verify(track: &Track, out: &Path) -> Result<Value, Failure> {
    let job = format!("/out/{}", track.index);
    let local = out.join(track.index.to_string());
    let exit = exec(DERIVE_SCRIPT, &[&job])?;
    if exit.trim() != "0" {
        let errors = fs::read_to_string(local.join("derived.err")).unwrap_or_default();
        return Err(format!("derive of {} failed: {errors}", track.member).into());
    }
    let derived: Value = serde_json::from_slice(&fs::read(local.join("derived/manifest.json"))?)?;
    let log = exec(VERIFY_SCRIPT, &[&job])?;
    let field = |key: &str| {
        log.lines()
            .find_map(|line| line.strip_prefix(&format!("{key}=")))
            .unwrap_or_default()
            .to_owned()
    };
    let pcm: Vec<(u64, String)> = log
        .lines()
        .filter_map(|line| line.strip_prefix("pcm="))
        .filter_map(|line| line.split_once(' '))
        .map(|(frames, hash)| (frames.parse().unwrap_or(0), hash.to_owned()))
        .collect();
    let [(base_frames, base_pcm), (_, flac_pcm), (_, aiff_pcm)] = pcm.as_slice() else {
        return Err(format!("verify output unreadable: {log}").into());
    };
    let channels = track.manifest["probe"]["channels"].as_u64().unwrap_or(2);
    let mp3_frames = field("mp3_bytes").trim().parse::<u64>().unwrap_or(0) / (2 * channels);
    let minutes = *base_frames as f64 / f64::from(BASE_RATE) / 60.0;

    let mut tags_ok = serde_json::Map::new();
    for format in ["flac", "aiff", "mp3"] {
        let probed: Value =
            serde_json::from_str(&field(&format!("tags.{format}"))).unwrap_or_default();
        let tags = probed["format"]["tags"]
            .as_object()
            .cloned()
            .unwrap_or_default();
        let get = |key: &str| {
            tags.iter()
                .find(|(name, _)| name.eq_ignore_ascii_case(key))
                .and_then(|(_, value)| value.as_str())
                .map(str::to_owned)
        };
        let has_cover = probed["streams"].as_array().is_some_and(|streams| {
            streams
                .iter()
                .any(|stream| stream["disposition"]["attached_pic"] == 1)
        });
        let expected_title = Path::new(&track.member)
            .file_stem()
            .map(|stem| stem.to_string_lossy().into_owned());
        let ok = get("title") == expected_title
            && get("date").is_some()
            && get("REPLAYGAIN_ALBUM_GAIN").as_deref()
                == derived["replaygain"]["album_gain"].as_str()
            && get("REPLAYGAIN_TRACK_PEAK").as_deref()
                == derived["replaygain"]["track_peak"].as_str()
            && has_cover;
        tags_ok.insert(format.to_owned(), json!(ok));
    }
    Ok(json!({
        "member": track.member,
        "minutes": minutes,
        "flac_pcm_same": flac_pcm == base_pcm,
        "aiff_pcm_same": aiff_pcm == base_pcm,
        "mp3_frames_same": mp3_frames == *base_frames,
        "mp3_matches_etherloom": field("ours_mp3") == field("etherloom_mp3"),
        "etherloom_mp3_extra_frames": (field("etherloom_mp3_bytes").trim().parse::<u64>().unwrap_or(0) / (2 * channels)).saturating_sub(mp3_frames),
        "tags_ok": tags_ok,
        "replaygain": derived["replaygain"],
        "seconds": derived["seconds"],
        "encode_seconds": derived["encode_seconds"],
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

fn summarize(rows: &[Value]) {
    let mut worst = [0.0_f64; 4];
    let labels = [
        ("merged_minus_joined", "integrated"),
        ("merged_minus_joined", "range"),
        ("merged_minus_ffmpeg", "integrated"),
        ("merged_minus_ffmpeg", "range"),
    ];
    let (mut checked, mut failed, mut minutes, mut seconds, mut encode) = (0, 0, 0.0, 0.0, 0.0);
    for row in rows {
        let result = &row["result"];
        if let Some(error) = result["error"].as_str() {
            eprintln!("  {}: {error}", row["group"]);
            continue;
        }
        for (slot, (block, key)) in worst.iter_mut().zip(labels) {
            if let Some(value) = result[block][key].as_f64() {
                *slot = slot.max(value.abs());
            }
        }
        eprintln!(
            "  {}: {} tracks, merged {} LUFS / {} LU, joined {} / {}, ffmpeg {} / {}",
            row["group"],
            result["tracks"],
            result["album"]["integrated_lufs"],
            result["album"]["range_lu"],
            result["joined"]["integrated_lufs"],
            result["joined"]["range_lu"],
            result["ffmpeg_concat"]["I"],
            result["ffmpeg_concat"]["LRA"],
        );
        for check in result["checks"].as_array().into_iter().flatten() {
            checked += 1;
            let passed = check["flac_pcm_same"] == true
                && check["aiff_pcm_same"] == true
                && check["mp3_frames_same"] == true
                && check["tags_ok"]
                    .as_object()
                    .is_some_and(|tags| tags.values().all(|ok| ok == true));
            if !passed {
                failed += 1;
                eprintln!("    failed: {check}");
            }
            minutes += check["minutes"].as_f64().unwrap_or(0.0);
            seconds += check["seconds"].as_f64().unwrap_or(0.0);
            encode += check["encode_seconds"].as_f64().unwrap_or(0.0);
        }
    }
    let same_as_etherloom = rows
        .iter()
        .flat_map(|row| {
            row["result"]["checks"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter(|check| check["mp3_matches_etherloom"] == true)
        .count();
    let etherloom_long = rows
        .iter()
        .flat_map(|row| {
            row["result"]["checks"]
                .as_array()
                .cloned()
                .unwrap_or_default()
        })
        .filter(|check| {
            check["etherloom_mp3_extra_frames"]
                .as_u64()
                .is_some_and(|extra| extra > 0)
        })
        .count();
    eprintln!(
        "xtask: worst |merged - joined| {:.3} LU integrated, {:.3} LU range; |merged - ffmpeg concat| {:.3} and {:.3}",
        worst[0], worst[1], worst[2], worst[3]
    );
    eprintln!(
        "xtask: {checked} tracks derived, {failed} failed a check, {same_as_etherloom} MP3s decode identical to etherloom's recipe over their length, {etherloom_long} of etherloom's run long"
    );
    if minutes > 0.0 {
        eprintln!(
            "xtask: derive {:.3} s per minute of audio ({:.3} in the encode), {CONCURRENT_JOBS} at once",
            seconds / minutes,
            encode / minutes
        );
    }
}
