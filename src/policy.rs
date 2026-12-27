use schemars::JsonSchema;
use serde::Serialize;

// Bump an output's revision when its snapshot hash moves or its meaning changes; the test below holds the record
pub const DEFAULT: Policy = Policy {
    base: BasePolicy {
        revision: 1,
        sample_rate: 44_100,
        bits: 16,
        soxr_precision: 28,
        soxr_cutoff: 0.95,
        dither: "triangular",
        flac_compression_level: 5,
        headroom_db: 0.1,
    },
    waveform: WaveformPolicy {
        revision: 1,
        format_version: 2,
        mode: WaveformMode::Overall,
        band_edges_hz: [200, 2000],
        crossover_order: "4th",
    },
    fingerprint: FingerprintPolicy {
        revision: 1,
        algorithm: 2,
        length_seconds: 120,
    },
    decode_budget: DecodeBudget {
        grace_cpu_seconds: 30.0,
        floor_realtime: 10.0,
        ceiling_cpu_seconds: 600.0,
    },
    analyzers: AnalyzerPolicy {
        max_seconds: 1800.0,
        bpm_fold_low: 80.0,
    },
    derive: DerivePolicy {
        stream: None,
        flac: FlacPolicy {
            revision: 1,
            tags: VORBIS_TAGS,
        },
        aiff: AiffPolicy {
            revision: 1,
            codec: "pcm_s16be",
            tags: ID3V23_TAGS,
        },
        mp3: Mp3Policy {
            revision: 1,
            bitrate_kbps: 320,
            quality: 3,
            tags: ID3V23_TAGS,
        },
        cover_max_bytes: 8 << 20,
    },
};

// Bumped with a change to `vorbis_comments`, `id3v2` or `mp4_metadata` in `src/derive.rs`; the rendition recipes hash them
const VORBIS_TAGS: u32 = 1;
const ID3V23_TAGS: u32 = 1;
const MP4_TAGS: u32 = 1;

pub(crate) const STREAM_BITRATES_KBPS: [u32; 2] = [128, 160];

pub(crate) fn stream(bitrate_kbps: u32) -> Option<StreamPolicy> {
    if !STREAM_BITRATES_KBPS.contains(&bitrate_kbps) {
        return None;
    }
    Some(StreamPolicy {
        revision: 1,
        codec: "opus",
        sample_rate: 48_000,
        soxr_precision: 28,
        soxr_cutoff: 0.95,
        bitrate_kbps,
        frame_ms: 20,
        compression_level: 10,
        container: "mp4",
        movie_timescale: 48_000,
        tags: MP4_TAGS,
    })
}

pub(crate) trait Recipe: Serialize {
    const NAME: &'static str;
}

#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub struct Policy {
    pub(crate) base: BasePolicy,
    pub(crate) waveform: WaveformPolicy,
    pub(crate) fingerprint: FingerprintPolicy,
    pub decode_budget: DecodeBudget,
    pub(crate) analyzers: AnalyzerPolicy,
    pub(crate) derive: DerivePolicy,
}

// ffmpeg's soxr wrapper has no phase option, so soxr's linear phase is implied
#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub(crate) struct BasePolicy {
    pub(crate) revision: u32,
    pub(crate) sample_rate: u32,
    pub(crate) bits: u32,
    pub(crate) soxr_precision: u32,
    pub(crate) soxr_cutoff: f64,
    pub(crate) dither: &'static str,
    pub(crate) flac_compression_level: u32,
    pub(crate) headroom_db: f64,
}

// Written out so an ffmpeg upgrade that moves a default cannot move the stream
#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub(crate) struct StreamPolicy {
    pub(crate) revision: u32,
    pub(crate) codec: &'static str,
    pub(crate) sample_rate: u32,
    pub(crate) soxr_precision: u32,
    pub(crate) soxr_cutoff: f64,
    pub(crate) bitrate_kbps: u32,
    pub(crate) frame_ms: u32,
    pub(crate) compression_level: u32,
    pub(crate) container: &'static str,
    pub(crate) movie_timescale: u32,
    pub(crate) tags: u32,
}

// Version 2 fixes the rest of the layout
#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub(crate) struct WaveformPolicy {
    pub(crate) revision: u32,
    pub(crate) format_version: u16,
    pub(crate) mode: WaveformMode,
    pub(crate) band_edges_hz: [u16; 2],
    pub(crate) crossover_order: &'static str,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(crate) enum WaveformMode {
    Overall,
}

impl WaveformMode {
    pub(crate) fn code(self) -> u8 {
        match self {
            Self::Overall => 2,
        }
    }
}

#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub(crate) struct FingerprintPolicy {
    pub(crate) revision: u32,
    pub(crate) algorithm: u32,
    pub(crate) length_seconds: u32,
}

// Thread CPU time, so a busy host cannot trip it; wall-clock limits belong to the caller
#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub struct DecodeBudget {
    pub grace_cpu_seconds: f64,
    pub(crate) floor_realtime: f64,
    pub ceiling_cpu_seconds: f64,
}

impl DecodeBudget {
    #[must_use]
    pub(crate) fn allows(&self, cpu_seconds: f64, audio_seconds: f64) -> bool {
        let allowed = (self.grace_cpu_seconds + audio_seconds / self.floor_realtime)
            .min(self.ceiling_cpu_seconds);
        cpu_seconds <= allowed
    }
}

// BPM folds by octaves into [bpm_fold_low, 2 x bpm_fold_low)
#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub(crate) struct AnalyzerPolicy {
    pub(crate) max_seconds: f64,
    pub(crate) bpm_fold_low: f64,
}

// A FLAC metadata block holds under 16 MiB, so the cover cap sits well inside it
#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub(crate) struct DerivePolicy {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub(crate) stream: Option<StreamPolicy>,
    pub(crate) flac: FlacPolicy,
    pub(crate) aiff: AiffPolicy,
    pub(crate) mp3: Mp3Policy,
    pub(crate) cover_max_bytes: u64,
}

// The base retagged, so only the tags are its own
#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub(crate) struct FlacPolicy {
    pub(crate) revision: u32,
    pub(crate) tags: u32,
}

#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub(crate) struct AiffPolicy {
    pub(crate) revision: u32,
    pub(crate) codec: &'static str,
    pub(crate) tags: u32,
}

#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub(crate) struct Mp3Policy {
    pub(crate) revision: u32,
    pub(crate) bitrate_kbps: u32,
    pub(crate) quality: u32,
    pub(crate) tags: u32,
}

impl Recipe for BasePolicy {
    const NAME: &'static str = "base";
}

impl Recipe for StreamPolicy {
    const NAME: &'static str = "stream";
}

impl Recipe for WaveformPolicy {
    const NAME: &'static str = "waveform";
}

impl Recipe for FingerprintPolicy {
    const NAME: &'static str = "fingerprint";
}

impl Recipe for FlacPolicy {
    const NAME: &'static str = "flac";
}

impl Recipe for AiffPolicy {
    const NAME: &'static str = "aiff";
}

impl Recipe for Mp3Policy {
    const NAME: &'static str = "mp3";
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::recipe;

    // Append a row with each bump and never edit one, so a recipe names one set of settings for good
    const RECORDED: &[(&str, u64, Option<u32>, &str)] = &[
        ("base", 1, None, "077fa51e"),
        ("stream", 1, Some(160), "e3d2ef40"),
        ("waveform", 1, None, "f2510de4"),
        ("fingerprint", 1, None, "f789992f"),
        ("flac", 1, None, "6faf410e"),
        ("aiff", 1, None, "87621b78"),
        ("mp3", 1, None, "0f9fd96a"),
        ("stream", 1, Some(128), "d1d323ea"),
    ];

    type Entry = (&'static str, u64, Option<u32>, String);

    fn entry<Settings: Recipe>(settings: &Settings, bitrate: Option<u32>) -> Entry {
        let revision = serde_json::to_value(settings).unwrap()["revision"]
            .as_u64()
            .unwrap();
        (
            Settings::NAME,
            revision,
            bitrate,
            recipe::of(settings).unwrap(),
        )
    }

    #[test]
    fn every_recipe_change_bumps_its_revision() {
        let derive = DEFAULT.derive;
        let mut current = vec![
            entry(&DEFAULT.base, None),
            entry(&DEFAULT.waveform, None),
            entry(&DEFAULT.fingerprint, None),
            entry(&derive.flac, None),
            entry(&derive.aiff, None),
            entry(&derive.mp3, None),
        ];
        for bitrate in STREAM_BITRATES_KBPS {
            current.push(entry(&stream(bitrate).unwrap(), Some(bitrate)));
        }
        let mut problems = Vec::new();
        for (name, revision, bitrate, recipe) in current {
            let label = bitrate.map_or_else(|| name.to_owned(), |kbps| format!("{name} {kbps}k"));
            let recorded = RECORDED
                .iter()
                .find(|(row_name, row_revision, row_bitrate, _)| {
                    (*row_name, *row_revision, *row_bitrate) == (name, revision, bitrate)
                });
            match recorded {
                None => problems.push(format!("{label} revision {revision} is new: record it as {recipe}")),
                Some((_, _, _, recorded)) if *recorded != recipe => problems.push(format!(
                    "{label}'s settings moved under revision {revision}: bump the revision and record its recipe {recipe}"
                )),
                Some(_) => {}
            }
        }
        assert!(problems.is_empty(), "{problems:#?}");
    }
}
