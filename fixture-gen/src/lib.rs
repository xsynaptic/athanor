#![expect(
    clippy::missing_errors_doc,
    reason = "Test support; every error is a fixture that cannot be built, and the calling test reports it"
)]

mod aiff;
mod alac;
mod caf;
mod catalogue;
pub mod ebu;
mod flac;
mod id3;
mod mp4;
mod pcm;
mod signal;
mod wav;

pub use catalogue::{Fixture, Kind, build, entries};
pub use pcm::{Pcm, Samples};
pub use signal::{Signal, amplitude, seconds_to_frames};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

// xtask writes the EBU cases with this for an outside meter to check
pub fn wav_f32(signal: &Signal) -> Result<Vec<u8>, Error> {
    wav::riff(&signal.to_f32(), wav::Header::Plain)
}
