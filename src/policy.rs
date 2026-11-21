use schemars::JsonSchema;
use serde::Serialize;

pub const DEFAULT: Policy = Policy {
    base: BasePolicy {
        sample_rate: 44_100,
        soxr_precision: 28,
        soxr_cutoff: 0.95,
        flac_compression_level: 5,
        headroom_db: 0.1,
    },
    stream: StreamPolicy {
        sample_rate: 48_000,
        soxr_precision: 28,
        soxr_cutoff: 0.95,
        bitrate_kbps: 160,
        frame_ms: 20,
        compression_level: 10,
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
        mp3_bitrate_kbps: 320,
        mp3_quality: 3,
        cover_max_bytes: 8 << 20,
    },
};

#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub struct Policy {
    pub(crate) base: BasePolicy,
    pub(crate) stream: StreamPolicy,
    pub decode_budget: DecodeBudget,
    pub(crate) analyzers: AnalyzerPolicy,
    pub(crate) derive: DerivePolicy,
}

// ffmpeg's soxr wrapper has no phase option, so soxr's linear phase is implied
#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub(crate) struct BasePolicy {
    pub(crate) sample_rate: u32,
    pub(crate) soxr_precision: u32,
    pub(crate) soxr_cutoff: f64,
    pub(crate) flac_compression_level: u32,
    pub(crate) headroom_db: f64,
}

// Written out so an ffmpeg upgrade that moves a default cannot move the stream
#[derive(Clone, Copy, Debug, Serialize, JsonSchema)]
pub(crate) struct StreamPolicy {
    pub(crate) sample_rate: u32,
    pub(crate) soxr_precision: u32,
    pub(crate) soxr_cutoff: f64,
    pub(crate) bitrate_kbps: u32,
    pub(crate) frame_ms: u32,
    pub(crate) compression_level: u32,
}

// Thread CPU time, so a congested box cannot trip it; wall-clock limits belong to the caller's job timeout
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
    pub(crate) mp3_bitrate_kbps: u32,
    pub(crate) mp3_quality: u32,
    pub(crate) cover_max_bytes: u64,
}
