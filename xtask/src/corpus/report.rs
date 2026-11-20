use std::collections::{BTreeMap, BTreeSet};
use std::error::Error;
use std::fmt::Write as _;
use std::fs;
use std::path::Path;

use serde_json::Value;

const EXAMPLES_PER_TAG: usize = 30;
const SLOW_DECODE_REALTIME: f64 = 100.0;
const SHORT_SECONDS: f64 = 2.0;
const LONG_SECONDS: f64 = 75.0 * 60.0;
const SLOWEST_READS: usize = 10;

#[expect(
    clippy::indexing_slicing,
    reason = "serde_json's Value index yields Null for a missing key and never panics"
)]
pub(crate) fn verdict(row: &Value) -> &'static str {
    let probe = &row["probe"];
    let ffmpeg = &row["ffmpeg"];
    if probe["timed_out"] == true {
        return "symphonia_timed_out";
    }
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
        (Some(_), true) if is_video(row["member"].as_str().unwrap_or_default()) => {
            "video_member_refused"
        }
        // Both decoders end on the same frame short of the header's count; ffmpeg just stays quiet
        (Some("truncated"), true)
            if probe["pcm_sha256"] == ffmpeg["sha256"]
                && probe["decoded_frames"] == ffmpeg["frames"] =>
        {
            "truncated_both_agree"
        }
        // RF64 waits on Symphonia PR #447, a recorded decision
        (Some("unsupported_format"), true)
            if matches!(probe["marker"].as_str(), Some("RF64" | "BW64")) =>
        {
            "policy_refusal"
        }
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

struct Anomaly {
    group: String,
    member: String,
    tag: String,
    detail: String,
}

#[expect(
    clippy::cast_precision_loss,
    reason = "Byte and frame counts stay far below 2^52"
)]
fn float(value: u64) -> f64 {
    value as f64
}

fn clip(text: &str, limit: usize) -> String {
    let flat: String = text
        .chars()
        .map(|character| {
            if character.is_control() {
                ' '
            } else {
                character
            }
        })
        .collect();
    flat.chars().take(limit).collect()
}

fn seconds(probe: &Value) -> Option<f64> {
    let frames = probe["decoded_frames"].as_u64()?;
    let rate = probe["sample_rate"].as_u64().filter(|rate| *rate > 0)?;
    Some(float(frames) / float(rate))
}

// Bonus clips ship in some archives; their soundtracks are lossy
fn is_video(member: &str) -> bool {
    member.rsplit_once('.').is_some_and(|(_, extension)| {
        matches!(
            extension.to_lowercase().as_str(),
            "avi" | "flv" | "m4v" | "mkv" | "mov" | "mp4" | "mpeg" | "mpg" | "webm" | "wmv"
        )
    })
}

fn sniffed_format(header: &Value) -> &str {
    header.get("format").and_then(Value::as_str).unwrap_or("")
}

fn expected_format(member: &str) -> Option<&'static str> {
    let extension = member.rsplit_once('.')?.1.to_lowercase();
    match extension.as_str() {
        "flac" => Some("flac"),
        "wav" | "wave" => Some("riff"),
        "aif" | "aiff" | "aifc" => Some("form"),
        _ => None,
    }
}

#[expect(
    clippy::indexing_slicing,
    reason = "serde_json's Value index yields Null for a missing key and never panics"
)]
fn member_anomalies(row: &Value) -> Vec<(String, String)> {
    let probe = &row["probe"];
    let ffmpeg = &row["ffmpeg"];
    let header = &row["header"];
    let member = row["member"].as_str().unwrap_or_default();
    let mut found: Vec<(String, String)> = Vec::new();
    let verdict = verdict(row);
    if verdict != "agree" {
        found.push((
            format!("verdict:{verdict}"),
            format!(
                "refusal {} {}; ffmpeg exit {} {}",
                probe["refusal"]["code"],
                clip(probe["refusal"]["detail"].as_str().unwrap_or_default(), 200),
                ffmpeg["exit"],
                clip(ffmpeg["errors"].as_str().unwrap_or_default(), 300)
            ),
        ));
    }
    if let Some(code) = probe["refusal"]["code"].as_str() {
        let detail = probe["refusal"]["detail"].as_str().unwrap_or_default();
        found.push((format!("refusal:{code}"), clip(detail, 200)));
    }
    for warning in probe["warnings"].as_array().into_iter().flatten() {
        let code = warning["code"].as_str().unwrap_or_default();
        let detail = warning["detail"].as_str().unwrap_or_default();
        found.push((format!("warning:{code}"), clip(detail, 200)));
    }
    if let Some(stopped) = probe["stopped_by"].as_str() {
        found.push(("stopped_by".into(), stopped.into()));
    }
    let accepted = probe["refusal"].is_null() && probe["crashed"].is_null();
    let claimed = probe["claimed_frames"].as_u64();
    let decoded = probe["decoded_frames"].as_u64();
    if accepted && claimed.is_some() && claimed != decoded {
        found.push((
            "claimed_frames_mismatch".into(),
            format!("claimed {claimed:?}, decoded {decoded:?}"),
        ));
    }
    if accepted && claimed.is_none() {
        found.push(("claimed_frames_absent".into(), String::new()));
    }
    if ffmpeg["timed_out"] == true || ffmpeg["exit"] == 124 {
        found.push(("ffmpeg_timeout".into(), String::new()));
    }
    if ffmpeg["exit"] == 0 && ffmpeg["errors"] != "" {
        let errors = ffmpeg["errors"].as_str().unwrap_or_default();
        found.push(("ffmpeg_stderr".into(), clip(errors, 300)));
    }
    if let (true, Some(duration)) = (accepted, seconds(probe)) {
        let decode = probe["decode_seconds"].as_f64().unwrap_or(0.0);
        if decode > 1.0 && duration / decode < SLOW_DECODE_REALTIME {
            found.push((
                "slow_decode".into(),
                format!("{:.0}x realtime", duration / decode),
            ));
        }
        if duration < SHORT_SECONDS {
            found.push(("very_short".into(), format!("{duration:.3} s")));
        }
        if duration > LONG_SECONDS {
            found.push(("long".into(), format!("{:.1} min", duration / 60.0)));
        }
    }
    if probe["bytes"] == 0 {
        found.push(("zero_bytes".into(), String::new()));
    }
    let float_source = matches!(probe["sample_format"].as_str(), Some("f32" | "f64"));
    if float_source && probe["peak_dbfs"].as_f64().is_some_and(|peak| peak > 0.0) {
        found.push((
            "float_over_full_scale".into(),
            probe["peak_dbfs"].to_string(),
        ));
    }
    found.extend(header_anomalies(member, header));
    found
}

#[expect(
    clippy::indexing_slicing,
    reason = "serde_json's Value index yields Null for a missing key and never panics"
)]
fn header_anomalies(member: &str, header: &Value) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    let format = sniffed_format(header);
    let placeholder_sizes = matches!(format, "rf64" | "bw64");
    if let Some(error) = header["error"].as_str() {
        found.push(("header_unreadable".into(), clip(error, 200)));
    }
    if header["id3_bytes"].as_u64().is_some_and(|bytes| bytes > 0) {
        found.push((
            "id3_prefix".into(),
            format!("{} bytes before {format}", header["id3_bytes"]),
        ));
    }
    if let Some(expected) = expected_format(member)
        && expected != format
        && !(expected == "riff" && placeholder_sizes)
    {
        found.push((
            "extension_mismatch".into(),
            format!("expected {expected}, found {format}"),
        ));
    }
    let info = &header["streaminfo"];
    if format == "flac" && info["min_block"] != info["max_block"] {
        found.push((
            "flac_variable_blocksize".into(),
            format!("{} to {}", info["min_block"], info["max_block"]),
        ));
    }
    if format == "flac" && header["vendor"].is_null() {
        found.push(("flac_no_vendor".into(), String::new()));
    }
    for block in header["blocks"].as_array().into_iter().flatten() {
        let name = block[0].as_str().unwrap_or_default();
        if name == "cuesheet" || name == "application" || name.starts_with("reserved") {
            found.push((format!("flac_block:{name}"), block[1].to_string()));
        }
    }
    if header["size_matches"] == false && !placeholder_sizes {
        found.push((
            "container_size_mismatch".into(),
            format!(
                "declared {}, file {}",
                header["declared_size"], header["file_size"]
            ),
        ));
    }
    if !header["chunk_past_eof"].is_null() && !placeholder_sizes {
        found.push((
            "chunk_past_eof".into(),
            header["chunk_past_eof"].to_string(),
        ));
    }
    if header["trailing_bytes"]
        .as_u64()
        .is_some_and(|bytes| bytes > 0)
    {
        found.push((
            "trailing_bytes".into(),
            header["trailing_bytes"].to_string(),
        ));
    }
    if format == "riff" && !matches!(header["fmt"]["tag"].as_u64(), Some(1 | 3 | 0xfffe)) {
        found.push(("wav_fmt_tag".into(), header["fmt"]["tag"].to_string()));
    }
    found
}

#[expect(
    clippy::indexing_slicing,
    reason = "serde_json's Value index yields Null for a missing key and never panics"
)]
fn group_anomalies(group: &Value, members: &[&Value]) -> Vec<(String, String)> {
    let mut found: Vec<(String, String)> = Vec::new();
    let stderr = group["unpack_stderr"].as_str().unwrap_or_default();
    if group["unpack_ok"] == false {
        found.push(("unpack_failed".into(), clip(stderr, 400)));
    } else if !stderr.is_empty() {
        found.push(("unpack_stderr".into(), clip(stderr, 400)));
    }
    if members.is_empty() {
        found.push(("no_audio_members".into(), String::new()));
    }
    for (tag, key) in [
        ("nested_archive", "nested_archives"),
        ("odd_name", "odd_names"),
    ] {
        let names = group[key].as_array().cloned().unwrap_or_default();
        if !names.is_empty() {
            let names: Vec<&str> = names.iter().filter_map(Value::as_str).collect();
            found.push((tag.into(), clip(&names.join(" | "), 400)));
        }
    }
    if group["slow_read"] == true {
        found.push(("slow_read".into(), format!("{:.1} MB/s", read_rate(group))));
    }
    let accepted: Vec<&&Value> = members
        .iter()
        .filter(|row| row["probe"]["refusal"].is_null() && row["probe"]["crashed"].is_null())
        .collect();
    for (tag, key) in [
        ("mixed_sample_rates", "sample_rate"),
        ("mixed_bit_depths", "bits_per_sample"),
        ("mixed_channels", "channels"),
        ("mixed_containers", "container"),
    ] {
        let values: BTreeSet<String> = accepted
            .iter()
            .map(|row| row["probe"][key].to_string())
            .collect();
        if values.len() > 1 {
            found.push((
                tag.into(),
                values.into_iter().collect::<Vec<_>>().join(", "),
            ));
        }
    }
    let lossy = members
        .iter()
        .filter(|row| row["probe"]["refusal"]["code"] == "lossy_codec")
        .count();
    if lossy > 0 {
        found.push((
            "lossy_members".into(),
            format!("{lossy} of {}", members.len()),
        ));
    }
    let token = group["format_token"]
        .as_str()
        .unwrap_or_default()
        .to_uppercase();
    let formats: BTreeSet<&str> = accepted
        .iter()
        .map(|row| sniffed_format(&row["header"]))
        .collect();
    let named = [("FLAC", "flac"), ("WAV", "riff"), ("AIF", "form")];
    for (word, format) in named {
        if token.contains(word) && !accepted.is_empty() && !formats.contains(format) {
            found.push((
                "name_vs_content".into(),
                format!(
                    "named {token}, holds {}",
                    formats.iter().copied().collect::<Vec<_>>().join(", ")
                ),
            ));
        }
    }
    found
}

fn read_rate(group: &Value) -> f64 {
    let bytes = group["bytes"].as_u64().unwrap_or(0);
    let seconds = group["read_seconds"].as_f64().unwrap_or(0.0);
    if seconds <= 0.0 {
        return 0.0;
    }
    float(bytes) / seconds / 1e6
}

fn tally<'a>(counts: &mut BTreeMap<String, usize>, key: impl Into<String> + 'a) {
    *counts.entry(key.into()).or_default() += 1;
}

fn table(
    output: &mut String,
    heading: &str,
    column: &str,
    counts: &BTreeMap<String, usize>,
) -> std::fmt::Result {
    let mut sorted: Vec<(&String, &usize)> = counts.iter().collect();
    sorted.sort_by(|left, right| right.1.cmp(left.1).then(left.0.cmp(right.0)));
    writeln!(
        output,
        "\n## {heading}\n\n| {column} | count |\n| --- | --- |"
    )?;
    for (key, count) in sorted {
        writeln!(output, "| `{}` | {count} |", key.replace('|', "\\|"))?;
    }
    Ok(())
}

#[expect(clippy::too_many_lines, reason = "Prototype report")]
pub(crate) fn write(
    state: &Path,
    title: &str,
    groups: &[Value],
    members: &[Value],
) -> Result<String, Box<dyn Error>> {
    let mut by_group: BTreeMap<&str, Vec<&Value>> = BTreeMap::new();
    for row in members {
        by_group
            .entry(row["group"].as_str().unwrap_or_default())
            .or_default()
            .push(row);
    }
    let mut anomalies = Vec::new();
    let mut verdicts = BTreeMap::new();
    let mut census = BTreeMap::new();
    let mut vendors = BTreeMap::new();
    let mut block_sizes = BTreeMap::new();
    let mut wav_formats = BTreeMap::new();
    let mut tokens = BTreeMap::new();
    let mut audio_seconds = 0.0;
    let mut decode_seconds = 0.0;
    let mut bytes_read = 0_u64;
    let mut read_seconds = 0.0;
    let mut compare_seconds = 0.0;
    for group in groups {
        let name = group["group"].as_str().unwrap_or_default();
        let rows = by_group.get(name).cloned().unwrap_or_default();
        tally(
            &mut tokens,
            group["format_token"].as_str().unwrap_or_default(),
        );
        bytes_read += group["bytes"].as_u64().unwrap_or(0);
        read_seconds += group["read_seconds"].as_f64().unwrap_or(0.0);
        compare_seconds += group["compare_seconds"].as_f64().unwrap_or(0.0);
        for (tag, detail) in group_anomalies(group, &rows) {
            anomalies.push(Anomaly {
                group: name.into(),
                member: String::new(),
                tag,
                detail,
            });
        }
        for row in &rows {
            let probe = &row["probe"];
            let header = &row["header"];
            tally(&mut verdicts, verdict(row));
            audio_seconds += seconds(probe).unwrap_or(0.0);
            decode_seconds += probe["decode_seconds"].as_f64().unwrap_or(0.0);
            if probe["refusal"].is_null() && probe["crashed"].is_null() {
                tally(
                    &mut census,
                    format!(
                        "{} {} {} Hz {}-bit {} ch {}",
                        probe["container"].as_str().unwrap_or("?"),
                        probe["codec"].as_str().unwrap_or("?"),
                        probe["sample_rate"],
                        probe["bits_per_sample"],
                        probe["channels"],
                        probe["sample_format"].as_str().unwrap_or("?")
                    ),
                );
            }
            match sniffed_format(header) {
                "flac" => {
                    tally(&mut vendors, header["vendor"].as_str().unwrap_or("(none)"));
                    let info = &header["streaminfo"];
                    tally(
                        &mut block_sizes,
                        format!("{} / {}", info["min_block"], info["max_block"]),
                    );
                }
                "riff" | "rf64" => {
                    let fmt = &header["fmt"];
                    tally(
                        &mut wav_formats,
                        format!(
                            "tag {} subformat {} bits {}",
                            fmt["tag"], fmt["subformat"], fmt["bits"]
                        ),
                    );
                }
                _ => {}
            }
            for (tag, detail) in member_anomalies(row) {
                anomalies.push(Anomaly {
                    group: name.into(),
                    member: row["member"].as_str().unwrap_or_default().into(),
                    tag,
                    detail,
                });
            }
        }
    }

    let mut tsv = String::from("group\tmember\ttag\tdetail\n");
    for anomaly in &anomalies {
        writeln!(
            tsv,
            "{}\t{}\t{}\t{}",
            anomaly.group, anomaly.member, anomaly.tag, anomaly.detail
        )?;
    }
    fs::write(state.join("anomalies.tsv"), tsv)?;

    let mut by_tag: BTreeMap<&str, Vec<&Anomaly>> = BTreeMap::new();
    for anomaly in &anomalies {
        by_tag
            .entry(anomaly.tag.as_str())
            .or_default()
            .push(anomaly);
    }
    let audio_minutes = audio_seconds / 60.0;
    let gigabytes = float(bytes_read) / 1e9;
    let mut output = format!("# Corpus: {title}\n\n## Totals\n\n");
    writeln!(
        output,
        "- {} archives or folders, {} members, {gigabytes:.1} GB read, {:.1} h of audio",
        groups.len(),
        members.len(),
        audio_minutes / 60.0
    )?;
    writeln!(
        output,
        "- reading: {read_seconds:.0} s, {:.1} MB/s overall",
        if read_seconds > 0.0 {
            float(bytes_read) / read_seconds / 1e6
        } else {
            0.0
        }
    )?;
    writeln!(
        output,
        "- comparing: {compare_seconds:.0} s; Symphonia decode {:.3} s per minute of audio (per thread, four at once)",
        if audio_minutes > 0.0 {
            decode_seconds / audio_minutes
        } else {
            0.0
        }
    )?;
    writeln!(
        output,
        "- wall per GB: {:.1} s",
        if gigabytes > 0.0 {
            (read_seconds + compare_seconds) / gigabytes
        } else {
            0.0
        }
    )?;
    let mut slowest: Vec<&Value> = groups
        .iter()
        .filter(|group| group["bytes"].as_u64().unwrap_or(0) > 64 << 20)
        .collect();
    slowest.sort_by(|left, right| read_rate(left).total_cmp(&read_rate(right)));
    writeln!(output, "\nSlowest reads over 64 MiB:\n")?;
    for group in slowest.iter().take(SLOWEST_READS) {
        writeln!(
            output,
            "- {:.1} MB/s: {}",
            read_rate(group),
            group["group"].as_str().unwrap_or_default()
        )?;
    }
    table(&mut output, "Verdicts", "verdict", &verdicts)?;
    let tag_counts: BTreeMap<String, usize> = by_tag
        .iter()
        .map(|(tag, list)| ((*tag).to_owned(), list.len()))
        .collect();
    table(&mut output, "Anomalies by tag", "tag", &tag_counts)?;
    writeln!(
        output,
        "\n## Anomalies, up to {EXAMPLES_PER_TAG} per tag (all in `anomalies.tsv`)"
    )?;
    for (tag, list) in &by_tag {
        writeln!(output, "\n### `{tag}` ({})\n", list.len())?;
        for anomaly in list.iter().take(EXAMPLES_PER_TAG) {
            let place = if anomaly.member.is_empty() {
                anomaly.group.clone()
            } else {
                format!("{} / {}", anomaly.group, anomaly.member)
            };
            if anomaly.detail.is_empty() {
                writeln!(output, "- {place}")?;
            } else {
                writeln!(output, "- {place}: {}", anomaly.detail)?;
            }
        }
    }
    table(
        &mut output,
        "Accepted members by format",
        "container, codec, rate, depth, channels, sample format",
        &census,
    )?;
    table(&mut output, "FLAC vendor strings", "vendor", &vendors)?;
    table(
        &mut output,
        "FLAC block sizes (min / max)",
        "block sizes",
        &block_sizes,
    )?;
    table(&mut output, "WAV formats", "fmt", &wav_formats)?;
    table(&mut output, "Archive format tokens", "token", &tokens)?;
    fs::write(state.join("report.md"), &output)?;

    let mut text = format!(
        "{} groups, {} members, {gigabytes:.1} GB, {:.1} h of audio\n",
        groups.len(),
        members.len(),
        audio_minutes / 60.0
    );
    for (verdict, count) in &verdicts {
        writeln!(text, "  {verdict}: {count}")?;
    }
    write!(
        text,
        "  {} anomalies under {} tags",
        anomalies.len(),
        by_tag.len()
    )?;
    Ok(text)
}
