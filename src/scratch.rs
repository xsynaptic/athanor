use std::fs::{self, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};

pub(crate) struct Scratch(PathBuf);

impl Scratch {
    pub(crate) fn new(path: PathBuf) -> Self {
        Self(path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        match discard(&self.0) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => {
                tracing::warn!(%error, path = %self.0.display(), "working file not removed");
            }
        }
    }
}

// Docker Desktop keeps a deleted file open on the host, so its space comes back only if the file is emptied first
fn discard(path: &Path) -> io::Result<()> {
    let emptied = OpenOptions::new().write(true).truncate(true).open(path);
    fs::remove_file(path)?;
    emptied.map(drop)
}

#[cfg(test)]
mod tests {
    use std::env;
    use std::process;

    use super::*;

    #[expect(
        clippy::disallowed_methods,
        reason = "The file stands in for a working file, which is never an output"
    )]
    #[test]
    fn a_handle_still_open_on_a_discarded_file_holds_no_bytes() {
        let path = env::temp_dir().join(format!("athanor-scratch-{}", process::id()));
        fs::write(&path, [1; 4096]).unwrap();
        let held = fs::File::open(&path).unwrap();
        drop(Scratch::new(path.clone()));
        assert!(!path.exists());
        assert_eq!(held.metadata().unwrap().len(), 0);
    }
}
