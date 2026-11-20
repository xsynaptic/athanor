use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

// Write then rename, so a crash never leaves a complete-looking output
pub(crate) fn commit(path: &Path, bytes: &[u8]) -> io::Result<()> {
    let partial = path.with_extension("partial");
    let mut file = OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .open(&partial)?;
    file.write_all(bytes)?;
    file.sync_all()?;
    fs::rename(&partial, path)
}
