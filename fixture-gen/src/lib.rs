#![expect(
    clippy::missing_errors_doc,
    reason = "Test support; every error is a fixture that cannot be built, and the calling test reports it"
)]

mod aiff;
mod alac;
mod beats;
mod caf;
mod catalogue;
pub mod ebu;
mod flac;
mod id3;
mod mp4;
mod ogg;
mod pcm;
mod signal;
mod wav;

pub use beats::{BeatPattern, beat_patterns};
pub use catalogue::{Fixture, Kind, build, entries};
pub use pcm::{Pcm, Samples};
pub use signal::{Signal, amplitude, seconds_to_frames};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

pub fn wav_f32(signal: &Signal) -> Result<Vec<u8>, Error> {
    wav::riff(&signal.to_f32(), wav::Header::Plain)
}

pub fn wav_s16(signal: &Signal) -> Result<Vec<u8>, Error> {
    wav::riff(&signal.quantize(16)?, wav::Header::Plain)
}

pub fn wav_claiming_16_bits(
    signal: &Signal,
    stored_bits: u16,
    container_bits: u16,
) -> Result<Vec<u8>, Error> {
    let mut pcm = signal.quantize(stored_bits)?;
    if let Samples::Int { bits, values } = &mut pcm.samples {
        for value in values {
            *value <<= container_bits - stored_bits;
        }
        *bits = container_bits;
    }
    wav::riff(&pcm, wav::Header::ExtensibleClaiming(16))
}

pub fn wav_f64(signal: &Signal) -> Result<Vec<u8>, Error> {
    wav::riff(&signal.to_f64(), wav::Header::Plain)
}

pub fn caf_alac_s24_claiming_16(signal: &Signal) -> Result<Vec<u8>, Error> {
    let pcm = signal.quantize(24)?;
    let stream = alac::alac(&pcm, alac::Encoding::Verbatim)?;
    caf::caf_alac_claiming(&pcm, &stream, 16)
}

pub fn caf_s16_after_unknown_chunks(signal: &Signal, chunks: usize) -> Result<Vec<u8>, Error> {
    caf::caf_lpcm_after(&signal.quantize(16)?, chunks)
}
