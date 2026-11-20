#![expect(
    clippy::indexing_slicing,
    clippy::too_many_lines,
    reason = "serde_json's Value index yields Null for a missing key and never panics; a prototype report"
)]

use std::error::Error;
use std::f64::consts::PI;
use std::fs;
use std::io::Read;
use std::ops::Range;
use std::path::Path;
use std::process::{Command, Stdio};
use std::thread;

use serde_json::{Value, json};

use crate::base_compare::build_toolbox;
use crate::corpus::{IMAGE, extension, members, status, unpack};
use crate::workspace_root;

const CONTAINER: &str = "media-ingest-seam";
const CONCURRENT_JOBS: usize = 4;
const WINDOW_SECONDS: f64 = 0.4;
const INTERIOR_GAP_SECONDS: f64 = 0.05;
const SEAM_HALF_SECONDS: f64 = 0.005;
const SINC_HALF_TAPS: i32 = 48;
// Broken joins the check must catch, as the head's offset from where it belongs: a frame dropped, one repeated, the encoder delay left in
const BROKEN_SHIFTS: &[(&str, f64)] = &[
    ("drop_one", -1.0),
    ("repeat_one", 1.0),
    ("delay_kept", 312.0),
];

type Failure = Box<dyn Error + Send + Sync>;

pub(crate) fn run(target: &str) -> bool {
    match try_run(target) {
        Ok(()) => true,
        Err(error) => {
            eprintln!("xtask: {error}");
            false
        }
    }
}

struct Track {
    name: String,
    channels: usize,
    base_rate: u32,
    base_frames: u64,
    stream: Value,
    base_loudness: Value,
    delay: u64,
    valid: u64,
    stream_head: Vec<f64>,
    stream_tail: Vec<f64>,
    resampled_head: Vec<f64>,
    resampled_tail: Vec<f64>,
    raw_frames: u64,
}

fn try_run(target: &str) -> Result<(), Box<dyn Error>> {
    let target = fs::canonicalize(target)?;
    let root = fs::canonicalize(workspace_root())?;
    build_toolbox(&root)?;
    let report = root.join("target/seam");
    let work = report.join("work");
    let out = report.join("out");
    let group = match extension(&target).as_str() {
        "zip" | "rar" => unpack(&target, &work)?,
        _ => target.clone(),
    };
    if out.exists() {
        fs::remove_dir_all(&out)?;
    }
    fs::create_dir_all(&out)?;
    let relative: Vec<String> = members(&group)?
        .iter()
        .map(|path| {
            path.strip_prefix(&group)
                .unwrap_or(path)
                .to_string_lossy()
                .into_owned()
        })
        .collect();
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
    let result = seams(&relative, &out);
    remove_container();
    let result = result.map_err(|error| error.to_string())?;
    let results_path = report.join("results.json");
    fs::write(&results_path, serde_json::to_vec_pretty(&result)?)?;
    eprintln!("xtask: results in {}", results_path.display());
    Ok(())
}

fn seams(relative: &[String], out: &Path) -> Result<Value, Failure> {
    let indexed: Vec<(usize, &String)> = relative.iter().enumerate().collect();
    let mut tracks = Vec::new();
    for chunk in indexed.chunks(CONCURRENT_JOBS) {
        let chunk_tracks = thread::scope(|scope| {
            let handles: Vec<_> = chunk
                .iter()
                .map(|(index, member)| scope.spawn(|| track(*index, member, out)))
                .collect();
            handles
                .into_iter()
                .map(|handle| {
                    handle
                        .join()
                        .unwrap_or_else(|_| Err("track thread panicked".into()))
                })
                .collect::<Vec<_>>()
        });
        for track in chunk_tracks {
            tracks.push(track?);
        }
    }
    let Some(first) = tracks.first() else {
        return Err("no tracks".into());
    };
    let channels = first.channels;
    let stream_rate = first.stream["sample_rate"].as_u64().unwrap_or(48_000);
    let ratio = f64::from(u32::try_from(stream_rate)?) / f64::from(first.base_rate);
    let window = seconds_to_frames(WINDOW_SECONDS, stream_rate);
    let margin = window + u64::try_from(SINC_HALF_TAPS)? + 400;

    // Seam k sits after track k, at joint time T_k on the joined base's own 48 kHz grid
    let mut boundaries = Vec::new();
    let mut joined_base_frames = 0_u64;
    for track in &tracks {
        joined_base_frames += track.base_frames;
        boundaries.push(precise(joined_base_frames) * ratio);
    }
    let seam_count = tracks.len().saturating_sub(1);
    let reference_ranges: Vec<Range<u64>> = boundaries
        .iter()
        .take(seam_count)
        .map(|boundary| {
            let center = whole(boundary.round());
            center.saturating_sub(margin)..center + margin
        })
        .collect();
    let joined_inputs: Vec<String> = (0..tracks.len())
        .flat_map(|index| ["-i".to_owned(), format!("/out/{index}/ours/base.flac")])
        .collect();
    let filter = tracks
        .first()
        .and_then(|track| track.stream["filter"].as_str())
        .unwrap_or_default()
        .to_owned();
    let mut args = vec!["-nostdin".to_owned(), "-v".to_owned(), "error".to_owned()];
    args.extend(joined_inputs);
    args.extend([
        "-filter_complex".to_owned(),
        format!("concat=n={}:v=0:a=1,{filter}", tracks.len()),
        "-f".to_owned(),
        "f32le".to_owned(),
        "pipe:1".to_owned(),
    ]);
    let (references, joined_stream_frames) = capture(&args, channels, &reference_ranges)?;

    let mut rows = Vec::new();
    for (index, pair) in tracks.windows(2).enumerate() {
        let [before, after] = pair else { continue };
        let (Some(reference), Some(range), Some(boundary)) = (
            references.get(index),
            reference_ranges.get(index),
            boundaries.get(index),
        ) else {
            continue;
        };
        let previous = if index == 0 {
            0.0
        } else {
            boundaries.get(index - 1).copied().unwrap_or(0.0)
        };
        let lookup = Reference {
            samples: reference,
            start: precise(range.start),
            channels,
        };
        let before_start = previous + precise(before.valid) - precise(window);
        let timing_jump = precise(before.valid) - (boundary - previous);
        // A player starts the next track right after the last valid frame, which sits within a frame of its true time
        let placed = previous + precise(before.valid);
        let judge = |tail: &[f64], head: &[f64], head_start: f64| {
            seam_figures(&lookup, tail, head, before_start, head_start, stream_rate)
        };
        let broken: serde_json::Map<String, Value> = BROKEN_SHIFTS
            .iter()
            .map(|(name, shift)| {
                (
                    (*name).to_owned(),
                    judge(&before.stream_tail, &after.stream_head, *boundary + shift),
                )
            })
            .collect();
        rows.push(json!({
            "seam": format!("{} | {}", before.name, after.name),
            "timing_jump_frames": timing_jump,
            "stream": judge(&before.stream_tail, &after.stream_head, *boundary),
            "stream_as_played": judge(&before.stream_tail, &after.stream_head, placed),
            "resampled_base": judge(&before.resampled_tail, &after.resampled_head, *boundary),
            "broken_stream": broken,
        }));
    }
    let track_rows: Vec<Value> = tracks
        .iter()
        .map(|track| {
            json!({
                "name": track.name,
                "base_frames": track.base_frames,
                "encoder_delay": track.delay,
                "valid_frames": track.valid,
                "exact_valid_frames": precise(track.base_frames) * ratio,
                "raw_frames": track.raw_frames,
                "packets": track.stream["container"]["packets"],
                "edit_list_agrees": track.stream["edit_list_agrees"],
                "base_integrated_lufs": track.base_loudness["integrated_lufs"],
                "stream_integrated_lufs": track.stream["decoded"]["integrated_lufs"],
                "base_true_peak_dbtp": track.base_loudness["true_peak_dbtp"],
                "stream_true_peak_dbtp": track.stream["decoded"]["true_peak_dbtp"],
                "stream_sample_peak_dbfs": track.stream["decoded"]["sample_peak_dbfs"],
                "average_kbps": track.stream["average_kbps"],
                "seconds": track.stream["seconds"],
            })
        })
        .collect();
    let summed_valid: u64 = tracks.iter().map(|track| track.valid).sum();
    let result = json!({
        "tracks": track_rows,
        "joined_base_frames": joined_base_frames,
        "joined_resampled_frames": joined_stream_frames,
        "summed_valid_frames": summed_valid,
        "seams": rows,
    });
    print_summary(&result);
    Ok(result)
}

fn track(index: usize, member: &str, out: &Path) -> Result<Track, Failure> {
    let job = format!("/out/{index}");
    let ingest = Command::new("docker")
        .args(["exec", CONTAINER, "sh", "-c"])
        .arg(r#"mkdir -p "$2" && /work/target/toolbox/release/media-ingest ingest "$1" --out "$2/ours" >/dev/null 2>"$2/ours.err""#)
        .args(["sh", &format!("/in/{member}"), &job])
        .status()?;
    if !ingest.success() {
        let errors =
            fs::read_to_string(out.join(index.to_string()).join("ours.err")).unwrap_or_default();
        return Err(format!("ingest of {member} failed: {errors}").into());
    }
    let manifest: Value = serde_json::from_slice(&fs::read(
        out.join(index.to_string()).join("ours/manifest.json"),
    )?)?;
    let stream = manifest["stream"].clone();
    let channels = usize::try_from(stream["channels"].as_u64().unwrap_or(2))?;
    let delay = stream["encoder_delay"].as_u64().unwrap_or(0);
    let valid = stream["valid_frames"].as_u64().unwrap_or(0);
    let rate = stream["sample_rate"].as_u64().unwrap_or(48_000);
    let window = seconds_to_frames(WINDOW_SECONDS, rate);
    let decode = [
        "-nostdin",
        "-v",
        "error",
        "-ignore_editlist",
        "1",
        "-flags2",
        "+skip_manual",
        "-request_sample_fmt",
        "flt",
        "-c:a",
        "libopus",
        "-i",
        &format!("{job}/ours/stream.mp4"),
        "-f",
        "f32le",
        "pipe:1",
    ]
    .map(str::to_owned);
    let (stream_windows, raw_frames) = capture(
        &decode,
        channels,
        &[delay..delay + window, delay + valid - window..delay + valid],
    )?;
    let filter = stream["filter"].as_str().unwrap_or_default();
    let resample = [
        "-nostdin",
        "-v",
        "error",
        "-i",
        &format!("{job}/ours/base.flac"),
        "-af",
        filter,
        "-f",
        "f32le",
        "pipe:1",
    ]
    .map(str::to_owned);
    let (resampled_windows, resampled_frames) =
        capture(&resample, channels, &[0..window, valid - window..valid])?;
    if resampled_frames != valid {
        return Err(format!(
            "{member}: the base resampled alone gives {resampled_frames} frames, the encoder saw {valid}"
        )
        .into());
    }
    let [stream_head, stream_tail] =
        <[Vec<f64>; 2]>::try_from(stream_windows).map_err(|_missing| "stream windows missing")?;
    let [resampled_head, resampled_tail] = <[Vec<f64>; 2]>::try_from(resampled_windows)
        .map_err(|_missing| "resampled windows missing")?;
    Ok(Track {
        name: member.to_owned(),
        channels,
        base_rate: u32::try_from(manifest["probe"]["sample_rate"].as_u64().unwrap_or(44_100))?,
        base_frames: stream["input_frames"].as_u64().unwrap_or(0),
        base_loudness: manifest["measurements"]["loudness"].clone(),
        stream,
        delay,
        valid,
        stream_head,
        stream_tail,
        resampled_head,
        resampled_tail,
        raw_frames,
    })
}

// Only the windows are kept, since a 74 min release decodes to 1.7 GB of f32
fn capture(
    ffmpeg_args: &[String],
    channels: usize,
    ranges: &[Range<u64>],
) -> Result<(Vec<Vec<f64>>, u64), Failure> {
    let mut child = Command::new("docker")
        .args(["exec", CONTAINER, "ffmpeg"])
        .args(ffmpeg_args)
        .stdout(Stdio::piped())
        .spawn()?;
    let mut stdout = child.stdout.take().ok_or("ffmpeg stdout missing")?;
    let mut kept: Vec<Vec<f64>> = ranges.iter().map(|_| Vec::new()).collect();
    let frame_bytes = channels * 4;
    let mut chunk = vec![0_u8; frame_bytes * 8192];
    let mut filled = 0;
    let mut seen = 0_u64;
    loop {
        let read = stdout.read(chunk.get_mut(filled..).unwrap_or_default())?;
        filled += read;
        let whole = filled / frame_bytes * frame_bytes;
        for (frame, bytes) in chunk
            .get(..whole)
            .unwrap_or_default()
            .chunks_exact(frame_bytes)
            .enumerate()
        {
            keep_frame(seen + frame as u64, bytes, ranges, &mut kept);
        }
        seen += (whole / frame_bytes) as u64;
        chunk.copy_within(whole..filled, 0);
        filled -= whole;
        if read == 0 {
            break;
        }
    }
    if !child.wait()?.success() {
        return Err(format!("ffmpeg {ffmpeg_args:?} failed").into());
    }
    Ok((kept, seen))
}

fn keep_frame(position: u64, bytes: &[u8], ranges: &[Range<u64>], kept: &mut [Vec<f64>]) {
    for (range, samples) in ranges.iter().zip(kept.iter_mut()) {
        if !range.contains(&position) {
            continue;
        }
        samples.extend(
            bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|sample| f64::from(f32::from_le_bytes(*sample))),
        );
    }
}

struct Reference<'a> {
    samples: &'a [f64],
    start: f64,
    channels: usize,
}

impl Reference<'_> {
    fn compare(&self, side: &[f64], start: f64, frames: Range<u64>, shift: f64) -> Energy {
        self.compare_emphasized(side, start, frames, shift, false)
    }

    // Kaiser-windowed sinc; the reference is band-limited to 0.87 of Nyquist, so 96 taps interpolate far below the codec's error
    // Every frame of a side shares one fraction, so the kernel is built once per comparison
    // The first difference tilts both signals up 6 dB an octave, so bass no longer hides a shift under the codec's noise
    #[expect(
        clippy::cast_possible_truncation,
        reason = "Positions inside a window of a few thousand frames"
    )]
    fn compare_emphasized(
        &self,
        side: &[f64],
        start: f64,
        frames: Range<u64>,
        shift: f64,
        emphasized: bool,
    ) -> Energy {
        let position = start + shift - self.start;
        let floor = position.floor();
        let fraction = position - floor;
        let kernel: Vec<f64> = (-SINC_HALF_TAPS + 1..=SINC_HALF_TAPS)
            .map(|offset| {
                let distance = f64::from(offset) - fraction;
                sinc(distance) * kaiser(distance / f64::from(SINC_HALF_TAPS))
            })
            .collect();
        let floor = floor as i64;
        let mut energy = Energy::default();
        let mut previous: Vec<Option<(f64, f64)>> = vec![None; self.channels];
        for frame in frames {
            let center = floor + i64::try_from(frame).unwrap_or(0);
            for (channel, last) in previous.iter_mut().enumerate() {
                let index = usize::try_from(frame).unwrap_or(0) * self.channels + channel;
                let actual = side.get(index).copied().unwrap_or(0.0);
                let reference = self.interpolate(center, &kernel, channel);
                let earlier = last.replace((reference, actual));
                energy.add_pair(emphasis(emphasized, earlier, reference, actual));
            }
        }
        energy
    }

    fn interpolate(&self, center: i64, kernel: &[f64], channel: usize) -> f64 {
        let mut sum = 0.0;
        for (offset, weight) in (-SINC_HALF_TAPS + 1..=SINC_HALF_TAPS).zip(kernel) {
            let Ok(index) = usize::try_from(center + i64::from(offset)) else {
                continue;
            };
            let Some(sample) = self.samples.get(index * self.channels + channel) else {
                continue;
            };
            sum += sample * weight;
        }
        sum
    }

    // A quarter-frame grid over ±2 frames, then a parabola through the lowest point and its neighbours
    // Sharpness is how far a one-frame shift lifts the residual above its floor; codec noise swamps a low one
    fn offset(&self, side: &[f64], start: f64, frames: &Range<u64>) -> (f64, f64) {
        let shifts: Vec<f64> = (-8..=8).map(|step| f64::from(step) * 0.25).collect();
        let residuals: Vec<f64> = shifts
            .iter()
            .map(|shift| {
                self.compare_emphasized(side, start, frames.clone(), *shift, true)
                    .residual
            })
            .collect();
        let lowest = residuals
            .iter()
            .enumerate()
            .min_by(|left, right| left.1.total_cmp(right.1))
            .map_or(8, |(index, _)| index);
        let (Some(left), Some(middle), Some(right), Some(shift)) = (
            lowest.checked_sub(1).and_then(|index| residuals.get(index)),
            residuals.get(lowest),
            residuals.get(lowest + 1),
            shifts.get(lowest),
        ) else {
            return (shifts.get(lowest).copied().unwrap_or(f64::NAN), f64::NAN);
        };
        let curvature = left - 2.0 * middle + right;
        // One frame from its floor, a parabola sampled at quarter frames rises eight times its second difference
        let sharpness = 10.0 * ((middle + 8.0 * curvature) / middle).log10();
        if curvature <= 0.0 {
            return (*shift, sharpness);
        }
        (
            shift + (0.25 * (left - right) / (2.0 * curvature)).clamp(-0.25, 0.25),
            sharpness,
        )
    }
}

fn emphasis(
    emphasized: bool,
    earlier: Option<(f64, f64)>,
    reference: f64,
    actual: f64,
) -> Option<(f64, f64)> {
    if !emphasized {
        return Some((reference, actual));
    }
    let (last_reference, last_actual) = earlier?;
    Some((reference - last_reference, actual - last_actual))
}

fn sinc(distance: f64) -> f64 {
    if distance.abs() < 1e-12 {
        return 1.0;
    }
    (PI * distance).sin() / (PI * distance)
}

fn kaiser(normalized: f64) -> f64 {
    const BETA: f64 = 9.0;
    if normalized.abs() >= 1.0 {
        return 0.0;
    }
    bessel_i0(BETA * (1.0 - normalized * normalized).sqrt()) / bessel_i0(BETA)
}

fn bessel_i0(value: f64) -> f64 {
    let mut sum = 1.0;
    let mut term = 1.0;
    for step in 1..40 {
        term *= (value / (2.0 * f64::from(step))).powi(2);
        sum += term;
    }
    sum
}

#[derive(Default)]
struct Energy {
    signal: f64,
    residual: f64,
    peak_residual: f64,
    samples: u64,
}

impl Energy {
    fn add(&mut self, reference: f64, actual: f64) {
        self.signal += reference * reference;
        let residual = actual - reference;
        self.residual += residual * residual;
        self.peak_residual = self.peak_residual.max(residual.abs());
        self.samples += 1;
    }

    fn add_pair(&mut self, pair: Option<(f64, f64)>) {
        if let Some((reference, actual)) = pair {
            self.add(reference, actual);
        }
    }

    fn merge(mut self, other: &Self) -> Self {
        self.signal += other.signal;
        self.residual += other.residual;
        self.peak_residual = self.peak_residual.max(other.peak_residual);
        self.samples += other.samples;
        self
    }

    fn figures(&self) -> Value {
        let decibels = |value: f64| 10.0 * value.log10();
        json!({
            "snr_db": decibels(self.signal / self.residual),
            "signal_rms_dbfs": decibels(self.signal / precise(self.samples)),
            "residual_peak_dbfs": 20.0 * self.peak_residual.log10(),
        })
    }
}

// The tail's first frame sits at `tail_start` and the head's at `head_start` on the reference's grid
fn seam_figures(
    reference: &Reference<'_>,
    tail: &[f64],
    head: &[f64],
    tail_start: f64,
    head_start: f64,
    rate: u64,
) -> Value {
    let channels = reference.channels;
    let gap = seconds_to_frames(INTERIOR_GAP_SECONDS, rate);
    let half = seconds_to_frames(SEAM_HALF_SECONDS, rate);
    let tail_frames = (tail.len() / channels) as u64;
    let head_frames = (head.len() / channels) as u64;
    let tail_interior = 0..tail_frames - gap;
    let head_interior = gap..head_frames;
    let seam = reference
        .compare(tail, tail_start, tail_frames - half..tail_frames, 0.0)
        .merge(&reference.compare(head, head_start, 0..half, 0.0));
    let mut before = reference
        .compare(tail, tail_start, tail_interior.clone(), 0.0)
        .figures();
    let (offset, sharpness) = reference.offset(tail, tail_start, &tail_interior);
    before["offset_frames"] = json!(offset);
    before["offset_sharpness_db"] = json!(sharpness);
    let mut after = reference
        .compare(head, head_start, head_interior.clone(), 0.0)
        .figures();
    let (offset, sharpness) = reference.offset(head, head_start, &head_interior);
    after["offset_frames"] = json!(offset);
    after["offset_sharpness_db"] = json!(sharpness);
    json!({ "before": before, "seam": seam.figures(), "after": after })
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Frame counts stay far below 2^52"
)]
fn precise(frames: u64) -> f64 {
    frames as f64
}

#[expect(
    clippy::cast_possible_truncation,
    clippy::cast_sign_loss,
    reason = "Non-negative frame positions far below 2^52"
)]
fn whole(frames: f64) -> u64 {
    frames as u64
}

fn seconds_to_frames(seconds: f64, rate: u64) -> u64 {
    whole((seconds * precise(rate)).round())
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

fn print_summary(result: &Value) {
    for track in result["tracks"].as_array().into_iter().flatten() {
        eprintln!(
            "  {}: delay {} valid {} (exact {:.3}) raw {} edit list {} | LUFS base {:.3} stream {:.3} | dBTP base {:.3} stream {:.3}",
            track["name"].as_str().unwrap_or_default(),
            track["encoder_delay"],
            track["valid_frames"],
            track["exact_valid_frames"].as_f64().unwrap_or(0.0),
            track["raw_frames"],
            track["edit_list_agrees"],
            track["base_integrated_lufs"].as_f64().unwrap_or(f64::NAN),
            track["stream_integrated_lufs"].as_f64().unwrap_or(f64::NAN),
            track["base_true_peak_dbtp"].as_f64().unwrap_or(f64::NAN),
            track["stream_true_peak_dbtp"].as_f64().unwrap_or(f64::NAN),
        );
    }
    eprintln!(
        "  joined base resampled once: {} frames; per-track valid counts sum to {}",
        result["joined_resampled_frames"], result["summed_valid_frames"]
    );
    let snr = |value: &Value| value["snr_db"].as_f64().unwrap_or(f64::NAN);
    let offset = |value: &Value| value["offset_frames"].as_f64().unwrap_or(f64::NAN);
    let sharp = |value: &Value| value["offset_sharpness_db"].as_f64().unwrap_or(f64::NAN);
    for seam in result["seams"].as_array().into_iter().flatten() {
        let stream = &seam["stream"];
        let played = &seam["stream_as_played"];
        let broken = &seam["broken_stream"];
        eprintln!(
            "  seam {}\n    jump {:+.3} frames | offset before {:+.3} ({:.1} dB sharp) after {:+.3} ({:.1} dB sharp) | SNR before {:.1} seam {:.1} after {:.1} dB\n    as played: seam {:.1} dB, after offset {:+.3} | base resampled alone: seam {:.1} dB\n    broken: drop one offset {:+.3} seam {:.1} dB, repeat one offset {:+.3} seam {:.1} dB, delay kept seam {:.1} dB",
            seam["seam"].as_str().unwrap_or_default(),
            seam["timing_jump_frames"].as_f64().unwrap_or(f64::NAN),
            offset(&stream["before"]),
            sharp(&stream["before"]),
            offset(&stream["after"]),
            sharp(&stream["after"]),
            snr(&stream["before"]),
            snr(&stream["seam"]),
            snr(&stream["after"]),
            snr(&played["seam"]),
            offset(&played["after"]),
            snr(&seam["resampled_base"]["seam"]),
            offset(&broken["drop_one"]["after"]),
            snr(&broken["drop_one"]["seam"]),
            offset(&broken["repeat_one"]["after"]),
            snr(&broken["repeat_one"]["seam"]),
            snr(&broken["delay_kept"]["seam"]),
        );
    }
}
