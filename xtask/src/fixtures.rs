use std::fs;
use std::path::Path;

use crate::workspace_root;

// The base's rate, which the analyzers measure at
const EBU_SAMPLE_RATE: u32 = 44_100;

// For outside tools (ffprobe, an ffmpeg meter, fuzz seeds); tests build the same bytes in memory
pub(crate) fn write() -> bool {
    let directory = workspace_root().join("target/fixtures");
    match try_write(&directory) {
        Ok(count) => {
            eprintln!("xtask: wrote {count} fixtures to {}", directory.display());
            true
        }
        Err(error) => {
            eprintln!("xtask: {error}");
            false
        }
    }
}

fn try_write(directory: &Path) -> Result<usize, fixture_gen::Error> {
    fs::create_dir_all(directory)?;
    let mut count = 0;
    for (name, _) in fixture_gen::entries() {
        fs::write(directory.join(name), fixture_gen::build(name)?.bytes)?;
        count += 1;
    }
    for case in fixture_gen::ebu::tech_3341()
        .iter()
        .chain(&fixture_gen::ebu::tech_3342())
    {
        let bytes = fixture_gen::wav_f32(&case.signal(EBU_SAMPLE_RATE)?)?;
        fs::write(directory.join(format!("ebu-{}.wav", case.id)), bytes)?;
        count += 1;
    }
    for pattern in fixture_gen::beat_patterns() {
        let bytes = fixture_gen::wav_s16(&pattern.signal(EBU_SAMPLE_RATE))?;
        fs::write(directory.join(format!("{}.wav", pattern.name)), bytes)?;
        count += 1;
    }
    Ok(count)
}
