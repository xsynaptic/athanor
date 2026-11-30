use std::fs::{self, File};
use std::io::{self, BufReader};
use std::path::Path;

use serde::de::DeserializeOwned;

use crate::fault::{self, Class};

// A directory opens on Unix and fails only at the first read, so it is refused here
pub(crate) fn open(path: &Path) -> io::Result<File> {
    let opened = File::open(path).and_then(|file| {
        if file.metadata()?.is_dir() {
            return Err(io::Error::other("is a directory"));
        }
        Ok(file)
    });
    opened.map_err(|failure| blame(path, &failure))
}

// Opening a FIFO waits for a writer, so the type is checked first
pub(crate) fn open_regular(path: &Path) -> io::Result<File> {
    let opened = fs::metadata(path).and_then(|metadata| {
        if !metadata.is_file() {
            return Err(io::Error::other("is not a regular file"));
        }
        File::open(path)
    });
    opened.map_err(|failure| blame(path, &failure))
}

fn blame(path: &Path, failure: &io::Error) -> io::Error {
    match fault::class(failure) {
        Class::Host => fault::context(failure, path.display()),
        Class::Caller | Class::Internal => fault::caller(format!("{}: {failure}", path.display())),
    }
}

pub(crate) fn read_json<T: DeserializeOwned>(path: &Path) -> io::Result<T> {
    let file = BufReader::new(open(path)?);
    serde_json::from_reader(file).map_err(|failure| json_fault(path, failure))
}

fn json_fault(path: &Path, failure: serde_json::Error) -> io::Error {
    if failure.is_io() {
        return fault::read_failed(path, &failure.into());
    }
    fault::caller(format!("{}: {failure}", path.display()))
}

#[cfg(test)]
mod tests {
    use std::io::Read;

    use rustix::io::Errno;

    use super::*;

    struct Failing;

    impl Read for Failing {
        fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
            Err(io::ErrorKind::ConnectionReset.into())
        }
    }

    #[test]
    fn a_missing_file_is_the_caller_s_and_a_device_that_fails_the_open_the_host_s() {
        let path = Path::new("job.json");
        let device = io::Error::from_raw_os_error(Errno::IO.raw_os_error());
        let device = blame(path, &device);
        assert_eq!(fault::class(&device), Class::Host, "{device}");
        let missing = blame(path, &io::Error::from(io::ErrorKind::NotFound));
        assert_eq!(fault::class(&missing), Class::Caller, "{missing}");
    }

    #[test]
    fn a_failed_read_is_not_bad_json() {
        let path = Path::new("job.json");
        let read = serde_json::from_reader::<_, u8>(Failing).unwrap_err();
        let error = json_fault(path, read);
        assert_eq!(fault::class(&error), Class::Host, "{error}");
        let cut = serde_json::from_str::<u8>("").unwrap_err();
        let error = json_fault(path, cut);
        assert_eq!(fault::class(&error), Class::Caller, "{error}");
    }
}
