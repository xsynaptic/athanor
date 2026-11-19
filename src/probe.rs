use std::fs::File;
use std::io::{self, Read};
use std::path::Path;
use std::time::Instant;

use rustix::time::{ClockId, clock_gettime};
use serde::Serialize;
use sha2::{Digest, Sha256};
use symphonia::core::audio::{Channels, GenericAudioBufferRef};
use symphonia::core::codecs::CodecParameters;
use symphonia::core::codecs::audio::well_known::{
    CODEC_ID_AAC, CODEC_ID_AC3, CODEC_ID_ADPCM_G722, CODEC_ID_ADPCM_G726, CODEC_ID_ADPCM_G726LE,
    CODEC_ID_ADPCM_IMA_QT, CODEC_ID_ADPCM_IMA_WAV, CODEC_ID_ADPCM_MS, CODEC_ID_ALAC, CODEC_ID_DCA,
    CODEC_ID_EAC3, CODEC_ID_FLAC, CODEC_ID_MP1, CODEC_ID_MP2, CODEC_ID_MP3, CODEC_ID_OPUS,
    CODEC_ID_PCM_ALAW, CODEC_ID_PCM_MULAW, CODEC_ID_VORBIS, CODEC_ID_WMA,
};
use symphonia::core::codecs::audio::{
    AudioCodecId, AudioCodecParameters, AudioDecoder, AudioDecoderOptions,
};
use symphonia::core::errors::Error as DecodeError;
use symphonia::core::formats::probe::Hint;
use symphonia::core::formats::{FormatOptions, FormatReader, TrackType};
use symphonia::core::io::{MediaSourceStream, MediaSourceStreamOptions};
use symphonia::core::meta::MetadataOptions;
use symphonia_common::apple::audio::alac::MagicCookie;

use crate::policy::{DecodeBudget, Policy};

const MIN_SAMPLE_RATE: u32 = 44_100;
const MAX_SAMPLE_RATE: u32 = 192_000;
const MIN_BITS: u32 = 16;
const MAX_CHANNELS: usize = 2;
const MAX_SECONDS: u64 = 8 * 3600;
const MAX_BYTES: u64 = 4 << 30;
// Provisional until the measurements step settles them
const NEAR_SILENT_DBFS: f64 = -60.0;
const CLIP_RUN: u32 = 3;
const STOPPED_BY_FRAME_LIMIT: &str = "frame limit";
const STOPPED_BY_BUDGET: &str = "decode budget";

const LOSSY_CODECS: &[AudioCodecId] = &[
    CODEC_ID_AAC,
    CODEC_ID_AC3,
    CODEC_ID_ADPCM_G722,
    CODEC_ID_ADPCM_G726,
    CODEC_ID_ADPCM_G726LE,
    CODEC_ID_ADPCM_IMA_QT,
    CODEC_ID_ADPCM_IMA_WAV,
    CODEC_ID_ADPCM_MS,
    CODEC_ID_DCA,
    CODEC_ID_EAC3,
    CODEC_ID_MP1,
    CODEC_ID_MP2,
    CODEC_ID_MP3,
    CODEC_ID_OPUS,
    CODEC_ID_PCM_ALAW,
    CODEC_ID_PCM_MULAW,
    CODEC_ID_VORBIS,
    CODEC_ID_WMA,
];

#[derive(Serialize)]
pub struct Notice {
    pub code: &'static str,
    pub detail: String,
}

#[derive(Serialize, Default)]
pub struct Report {
    pub bytes: u64,
    pub marker: String,
    pub container: Option<&'static str>,
    pub codec: Option<String>,
    pub sample_rate: Option<u32>,
    pub channels: Option<usize>,
    pub bits_per_sample: Option<u32>,
    pub sample_format: Option<&'static str>,
    pub claimed_frames: Option<u64>,
    pub decoded_frames: u64,
    pub md5: &'static str,
    pub pcm_sha256: Option<String>,
    pub stopped_by: Option<String>,
    pub peak_dbfs: Option<f64>,
    pub clip_runs: u64,
    pub refusal: Option<Notice>,
    pub warnings: Vec<Notice>,
    pub decode_seconds: f64,
    pub decode_cpu_seconds: f64,
}

fn notice(code: &'static str, detail: impl Into<String>) -> Notice {
    Notice {
        code,
        detail: detail.into(),
    }
}

fn read_marker(path: &Path) -> io::Result<String> {
    let mut head = [0_u8; 4];
    let mut file = File::open(path)?;
    let read = file.read(&mut head)?;
    Ok(head
        .iter()
        .take(read)
        .flat_map(|byte| std::ascii::escape_default(*byte))
        .map(char::from)
        .collect())
}

#[expect(
    clippy::missing_errors_doc,
    reason = "Prototype; step 4 narrows the public surface"
)]
pub fn probe(path: &Path, policy: &Policy) -> io::Result<Report> {
    let mut report = Report {
        bytes: std::fs::metadata(path)?.len(),
        marker: read_marker(path)?,
        md5: "n/a",
        ..Report::default()
    };
    if report.bytes > MAX_BYTES {
        report.refusal = Some(notice("too_large", format!("{} bytes", report.bytes)));
        return Ok(report);
    }
    let started = Instant::now();
    decode(path, &mut report, &policy.decode_budget)?;
    report.decode_seconds = started.elapsed().as_secs_f64();
    classify(&mut report);
    Ok(report)
}

pub(crate) struct Source {
    format: Box<dyn FormatReader>,
    decoder: Box<dyn AudioDecoder>,
    track_id: u32,
    pub(crate) params: AudioCodecParameters,
}

impl Source {
    pub(crate) fn next_buffer(&mut self) -> Result<Option<GenericAudioBufferRef<'_>>, DecodeError> {
        loop {
            let Some(packet) = self.format.next_packet()? else {
                return Ok(None);
            };
            if packet.track_id != self.track_id {
                continue;
            }
            return self.decoder.decode(&packet).map(Some);
        }
    }
}

// `None` with the refusal recorded when the file never reaches a decoder
pub(crate) fn open(path: &Path, report: &mut Report) -> io::Result<Option<Source>> {
    let stream = MediaSourceStream::new(
        Box::new(File::open(path)?),
        MediaSourceStreamOptions::default(),
    );
    let format = match symphonia::default::get_probe().probe(
        &Hint::new(),
        stream,
        FormatOptions::default(),
        MetadataOptions::default(),
    ) {
        Ok(format) => format,
        Err(error) => {
            report.refusal = Some(notice("unsupported_format", format!("{error}")));
            return Ok(None);
        }
    };
    report.container = Some(format.format_info().short_name);

    let Some(track) = format.default_track(TrackType::Audio) else {
        report.refusal = Some(notice("unsupported_format", "no audio track"));
        return Ok(None);
    };
    let track_id = track.id;
    report.claimed_frames = track.num_frames;
    let Some(CodecParameters::Audio(params)) = track.codec_params.clone() else {
        report.refusal = Some(notice("unsupported_format", "no audio codec parameters"));
        return Ok(None);
    };
    report.codec = Some(codec_name(params.codec));
    report.sample_rate = params.sample_rate;
    report.channels = params.channels.as_ref().map(Channels::count);
    report.bits_per_sample = params.bits_per_sample.filter(|bits| *bits > 0);
    // CAF writes 0 and MP4 nothing for ALAC, whose depth lives in the magic cookie
    if params.codec == CODEC_ID_ALAC && report.bits_per_sample.is_none() {
        report.bits_per_sample = params
            .extra_data
            .as_deref()
            .and_then(|cookie| MagicCookie::read(cookie).ok())
            .map(|cookie| u32::from(cookie.bit_depth));
    }

    // MP3 in a WAV demuxes and fails only at the decoder lookup, so the codec id decides
    if LOSSY_CODECS.contains(&params.codec) {
        report.refusal = Some(notice("lossy_codec", codec_name(params.codec)));
        return Ok(None);
    }
    let decoder = match symphonia::default::get_codecs()
        .make_audio_decoder(&params, &AudioDecoderOptions::default().verify(true))
    {
        Ok(decoder) => decoder,
        Err(error) => {
            report.refusal = Some(notice("unsupported_format", format!("{error}")));
            return Ok(None);
        }
    };
    Ok(Some(Source {
        format,
        decoder,
        track_id,
        params,
    }))
}

fn thread_cpu_seconds() -> f64 {
    let now = clock_gettime(ClockId::ThreadCPUTime);
    #[expect(
        clippy::cast_precision_loss,
        reason = "Seconds of CPU time stay far below 2^52"
    )]
    let seconds = now.tv_sec as f64 + now.tv_nsec as f64 / 1e9;
    seconds
}

#[expect(
    clippy::too_many_lines,
    reason = "Prototype; split once the decode loop settles"
)]
fn decode(path: &Path, report: &mut Report, budget: &DecodeBudget) -> io::Result<()> {
    let Some(mut source) = open(path, report)? else {
        return Ok(());
    };
    let codec = source.params.codec;
    let bits = report.bits_per_sample.unwrap_or(32).clamp(1, 32);
    let full_scale = i32::MAX & !((1_i32 << (32 - bits)).wrapping_sub(1));
    let rate = source.params.sample_rate.unwrap_or(MAX_SAMPLE_RATE);
    let frame_limit = u64::from(rate) * MAX_SECONDS;
    let started_cpu = thread_cpu_seconds();
    let mut hasher = Sha256::new();
    let mut ints: Vec<i32> = Vec::new();
    let mut floats: Vec<f64> = Vec::new();
    let mut singles: Vec<f32> = Vec::new();
    let mut bytes: Vec<u8> = Vec::new();
    let mut peak = 0.0_f64;
    let mut runs: Vec<u32> = Vec::new();

    loop {
        let buffer = match source.next_buffer() {
            Ok(Some(buffer)) => buffer,
            Ok(None) => break,
            Err(error) => {
                report.stopped_by = Some(describe(&error));
                break;
            }
        };
        let channels = buffer.spec().channels().count().max(1);
        report.sample_rate = Some(buffer.spec().rate());
        report.channels = Some(channels);
        runs.resize(channels, 0);
        report.decoded_frames += u64::try_from(buffer.frames()).unwrap_or(u64::MAX);
        bytes.clear();
        match buffer {
            GenericAudioBufferRef::F32(_) => {
                report.sample_format = Some("f32");
                buffer.copy_to_vec_interleaved(&mut singles);
                for (index, sample) in singles.iter().enumerate() {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                    let magnitude = f64::from(sample.abs());
                    peak = peak.max(magnitude);
                    track_clip(&mut runs, index % channels, magnitude >= 1.0, report);
                }
            }
            GenericAudioBufferRef::F64(_) => {
                report.sample_format = Some("f64");
                buffer.copy_to_vec_interleaved(&mut floats);
                for (index, sample) in floats.iter().enumerate() {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                    peak = peak.max(sample.abs());
                    track_clip(&mut runs, index % channels, sample.abs() >= 1.0, report);
                }
            }
            GenericAudioBufferRef::U8(_)
            | GenericAudioBufferRef::U16(_)
            | GenericAudioBufferRef::U24(_)
            | GenericAudioBufferRef::U32(_)
            | GenericAudioBufferRef::S8(_)
            | GenericAudioBufferRef::S16(_)
            | GenericAudioBufferRef::S24(_)
            | GenericAudioBufferRef::S32(_) => {
                report.sample_format = Some("int");
                buffer.copy_to_vec_interleaved(&mut ints);
                for (index, sample) in ints.iter().enumerate() {
                    bytes.extend_from_slice(&sample.to_le_bytes());
                    peak = peak.max(f64::from(*sample).abs() / 2_147_483_648.0);
                    let pinned = *sample >= full_scale || *sample == i32::MIN;
                    track_clip(&mut runs, index % channels, pinned, report);
                }
            }
        }
        hasher.update(&bytes);
        if report.decoded_frames > frame_limit {
            report.stopped_by = Some(STOPPED_BY_FRAME_LIMIT.to_owned());
            break;
        }
        #[expect(
            clippy::cast_precision_loss,
            reason = "Frame counts stay far below 2^52"
        )]
        let audio_seconds = report.decoded_frames as f64 / f64::from(rate);
        report.decode_cpu_seconds = thread_cpu_seconds() - started_cpu;
        if !budget.allows(report.decode_cpu_seconds, audio_seconds) {
            report.stopped_by = Some(STOPPED_BY_BUDGET.to_owned());
            break;
        }
    }

    report.md5 = match source.decoder.finalize().verify_ok {
        Some(true) => "match",
        Some(false) => "mismatch",
        None if codec == CODEC_ID_FLAC => "absent",
        None => "n/a",
    };
    report.pcm_sha256 = Some(
        hasher
            .finalize()
            .iter()
            .flat_map(|byte| [byte >> 4, byte & 0xf])
            .filter_map(|nibble| char::from_digit(u32::from(nibble), 16))
            .collect(),
    );
    if report.decoded_frames > 0 {
        report.peak_dbfs = Some(20.0 * peak.log10());
    }
    Ok(())
}

fn track_clip(runs: &mut [u32], channel: usize, pinned: bool, report: &mut Report) {
    let Some(run) = runs.get_mut(channel) else {
        return;
    };
    if !pinned {
        *run = 0;
        return;
    }
    *run += 1;
    if *run == CLIP_RUN {
        report.clip_runs += 1;
    }
}

fn describe(error: &DecodeError) -> String {
    if let DecodeError::IoError(io) = error {
        return format!("io: {:?}: {io}", io.kind());
    }
    format!("{error}")
}

fn codec_name(codec: AudioCodecId) -> String {
    symphonia::default::get_codecs()
        .get_audio_decoder(codec)
        .map_or_else(
            || format!("{codec:?}"),
            |info| info.codec.info.short_name.to_owned(),
        )
}

fn classify(report: &mut Report) {
    if report.refusal.is_none() {
        report.refusal = refusal(report);
    }
    if report.refusal.is_some() {
        return;
    }
    if report.channels == Some(1) {
        report.warnings.push(notice("mono", "1 channel"));
    }
    if report.md5 == "absent" {
        report
            .warnings
            .push(notice("checksum_absent", "FLAC MD5 unset"));
    }
    if report.clip_runs > 0 {
        report.warnings.push(notice(
            "clipping",
            format!(
                "{} runs of {CLIP_RUN}+ samples at full scale",
                report.clip_runs
            ),
        ));
    }
    if let Some(peak) = report.peak_dbfs
        && peak < NEAR_SILENT_DBFS
    {
        report
            .warnings
            .push(notice("near_silent", format!("peak {peak:.1} dBFS")));
    }
}

fn refusal(report: &Report) -> Option<Notice> {
    if let Some(channels) = report.channels
        && channels > MAX_CHANNELS
    {
        return Some(notice("too_many_channels", format!("{channels}")));
    }
    if let Some(rate) = report.sample_rate {
        if rate < MIN_SAMPLE_RATE {
            return Some(notice("sample_rate_too_low", format!("{rate} Hz")));
        }
        if rate > MAX_SAMPLE_RATE {
            return Some(notice("sample_rate_too_high", format!("{rate} Hz")));
        }
    }
    if report.sample_format == Some("int")
        && let Some(bits) = report.bits_per_sample
        && bits < MIN_BITS
    {
        return Some(notice("bit_depth_too_low", format!("{bits} bits")));
    }
    if let Some(stopped_by) = &report.stopped_by {
        if stopped_by == STOPPED_BY_FRAME_LIMIT {
            return Some(notice("too_long", format!("over {MAX_SECONDS} s")));
        }
        if stopped_by == STOPPED_BY_BUDGET {
            return Some(notice(
                "decode_too_slow",
                format!(
                    "{:.1} s of CPU for {} frames",
                    report.decode_cpu_seconds, report.decoded_frames
                ),
            ));
        }
        if stopped_by.starts_with("io: UnexpectedEof") {
            return Some(notice("truncated", stopped_by.clone()));
        }
        return Some(notice("corrupt", stopped_by.clone()));
    }
    // After the stops, since an MD5 over a decode cut short always mismatches
    if report.md5 == "mismatch" {
        return Some(notice("corrupt", "FLAC MD5 mismatch"));
    }
    if let Some(claimed) = report.claimed_frames
        && report.decoded_frames < claimed
    {
        let detail = format!("decoded {} of {claimed} frames", report.decoded_frames);
        if report.md5 == "n/a" {
            return Some(notice("truncated", detail));
        }
        // Symphonia's FLAC reader resyncs past a frame whose CRC fails, so a short count is damage
        return Some(notice("corrupt", detail));
    }
    if report.decoded_frames == 0 {
        return Some(notice("empty", "no decoded frames"));
    }
    None
}
