use std::error::Error;
use std::fs::File;
use std::io;
use std::path::Path;

// `InvalidInput` exits 64, so 70 always means a fault in the tool or its tools
pub(crate) fn error(message: impl Into<Box<dyn Error + Send + Sync>>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

// A directory opens on Unix and fails only at the first read, so it is refused here
pub(crate) fn open(path: &Path) -> io::Result<File> {
    let opened = File::open(path).and_then(|file| {
        if file.metadata()?.is_dir() {
            return Err(io::Error::other("is a directory"));
        }
        Ok(file)
    });
    opened.map_err(|failure| error(format!("{}: {failure}", path.display())))
}
