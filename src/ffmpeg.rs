pub(crate) const FFMPEG: &str = "ffmpeg";

#[derive(Clone, Copy)]
pub(crate) enum Pcm {
    S16,
    S32,
    F32,
    F64,
}

impl Pcm {
    fn name(self) -> &'static str {
        match self {
            Self::S16 => "s16le",
            Self::S32 => "s32le",
            Self::F32 => "f32le",
            Self::F64 => "f64le",
        }
    }
}

// Info when the pass reads a filter's summary back from the log
#[derive(Clone, Copy)]
pub(crate) enum Log {
    Error,
    Info,
}

// ffmpeg's SIMD rounds per CPU (arm64's NEON dither, amd64's LPC search); its C path is the same base on both
// Only the base's passes take it, since dropping SIMD elsewhere would move the stream's and the measure files' bytes
#[derive(Clone, Copy)]
pub(crate) enum Simd {
    On,
    Off,
}

pub(crate) struct RawInput {
    pub(crate) pcm: Pcm,
    pub(crate) rate: u32,
    pub(crate) channels: usize,
    pub(crate) log: Log,
    pub(crate) simd: Simd,
}

impl RawInput {
    // Interleaved PCM on stdin, as the tool decoded it
    pub(crate) fn args(&self) -> Vec<String> {
        let mut args = Vec::new();
        if matches!(self.simd, Simd::Off) {
            args.extend(["-cpuflags", "0"].map(str::to_owned));
        }
        args.extend(quiet(self.log));
        args.extend(
            [
                "-f",
                self.pcm.name(),
                "-ar",
                &self.rate.to_string(),
                "-ch_layout",
                layout(self.channels),
                "-i",
                "pipe:0",
            ]
            .map(str::to_owned),
        );
        args
    }
}

pub(crate) fn quiet(log: Log) -> Vec<String> {
    let level = match log {
        Log::Error => "error",
        Log::Info => "info",
    };
    ["-nostdin", "-hide_banner", "-nostats", "-v", level]
        .map(str::to_owned)
        .to_vec()
}

fn layout(channels: usize) -> &'static str {
    if channels == 1 {
        return "mono";
    }
    "stereo"
}
