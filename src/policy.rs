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
    decode_budget: DecodeBudget {
        grace_cpu_seconds: 30.0,
        floor_realtime: 10.0,
        ceiling_cpu_seconds: 600.0,
    },
};

#[derive(Clone, Copy, Debug, Serialize)]
pub struct Policy {
    pub base: BasePolicy,
    pub decode_budget: DecodeBudget,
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
