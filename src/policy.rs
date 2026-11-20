use serde::Serialize;

// Prototype defaults; the TOML policy file replaces this constant once the outputs are judged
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

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Policy {
    pub base: BasePolicy,
    pub stream: StreamPolicy,
    pub decode_budget: DecodeBudget,
    pub analyzers: AnalyzerPolicy,
    pub derive: DerivePolicy,
}

// ffmpeg's soxr wrapper exposes no phase option, so the resample is always soxr's linear phase
#[derive(Clone, Copy, Debug, Serialize)]
pub struct BasePolicy {
    pub sample_rate: u32,
    pub soxr_precision: u32,
    pub soxr_cutoff: f64,
    pub flac_compression_level: u32,
    pub headroom_db: f64,
}

// Written out so an ffmpeg upgrade that moves a default cannot move the stream
#[derive(Clone, Copy, Debug, Serialize)]
pub struct StreamPolicy {
    pub sample_rate: u32,
    pub soxr_precision: u32,
    pub soxr_cutoff: f64,
    pub bitrate_kbps: u32,
    pub frame_ms: u32,
    pub compression_level: u32,
}

// Thread CPU time, so a congested box cannot trip it; wall-clock limits belong to the caller's job timeout
#[derive(Clone, Copy, Debug, Serialize)]
pub struct DecodeBudget {
    pub grace_cpu_seconds: f64,
    pub floor_realtime: f64,
    pub ceiling_cpu_seconds: f64,
}

impl DecodeBudget {
    #[must_use]
    pub fn allows(&self, cpu_seconds: f64, audio_seconds: f64) -> bool {
        let allowed = (self.grace_cpu_seconds + audio_seconds / self.floor_realtime)
            .min(self.ceiling_cpu_seconds);
        cpu_seconds <= allowed
    }
}

// BPM folds by octaves into [bpm_fold_low, 2 x bpm_fold_low); the admin's halve and double buttons take what lands outside
#[derive(Clone, Copy, Debug, Serialize)]
pub struct AnalyzerPolicy {
    pub max_seconds: f64,
    pub bpm_fold_low: f64,
}

// LAME's own default quality, which etherloom's ffmpeg leaves unset; a FLAC metadata block holds under 16 MiB, so the cover cap sits well inside it
#[derive(Clone, Copy, Debug, Serialize)]
pub struct DerivePolicy {
    pub mp3_bitrate_kbps: u32,
    pub mp3_quality: u32,
    pub cover_max_bytes: u64,
}
