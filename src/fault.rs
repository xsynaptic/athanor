use std::error::Error;
use std::fmt;
use std::io;
use std::path::Path;

use rustix::io::Errno;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Class {
    Caller,
    Host,
    Internal,
}

#[derive(Debug)]
enum Fault {
    Caller(String),
    Host(String),
}

impl fmt::Display for Fault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Caller(message) | Self::Host(message) => formatter.write_str(message),
        }
    }
}

impl Error for Fault {}

pub(crate) fn caller(message: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, Fault::Caller(message.into()))
}

pub(crate) fn host(kind: io::ErrorKind, message: impl Into<String>) -> io::Error {
    io::Error::new(kind, Fault::Host(message.into()))
}

pub(crate) fn read_failed(path: &Path, error: &io::Error) -> io::Error {
    host(
        error.kind(),
        format!("{}: read failed: {error}", path.display()),
    )
}

#[must_use]
pub(crate) fn class(error: &io::Error) -> Class {
    let fault = error
        .get_ref()
        .and_then(|payload| payload.downcast_ref::<Fault>());
    match fault {
        Some(Fault::Caller(_)) => Class::Caller,
        Some(Fault::Host(_)) => Class::Host,
        None if is_host(error) => Class::Host,
        None => Class::Internal,
    }
}

fn is_host(error: &io::Error) -> bool {
    // WouldBlock is EAGAIN, which only a fork at the process limit returns here
    if matches!(
        error.kind(),
        io::ErrorKind::StorageFull
            | io::ErrorKind::QuotaExceeded
            | io::ErrorKind::OutOfMemory
            | io::ErrorKind::WouldBlock
    ) {
        return true;
    }
    error.raw_os_error().is_some_and(|code| {
        [Errno::IO, Errno::MFILE, Errno::NFILE]
            .iter()
            .any(|errno| errno.raw_os_error() == code)
    })
}

pub(crate) fn context(error: &io::Error, prefix: impl fmt::Display) -> io::Error {
    reworded(error, format!("{prefix}: {error}"))
}

// A new message drops the errno, so the payload carries the class
fn reworded(error: &io::Error, message: String) -> io::Error {
    match class(error) {
        Class::Caller => io::Error::new(error.kind(), Fault::Caller(message)),
        Class::Host => host(error.kind(), message),
        Class::Internal => io::Error::new(error.kind(), message),
    }
}

// lofty wraps the `io::Error` it hit, so the kind and class are taken from its source chain
pub(crate) fn from_chain(error: &(dyn Error + 'static)) -> io::Error {
    let mut message = error.to_string();
    let mut found: Option<&io::Error> = None;
    let mut source = error.source();
    while let Some(current) = source {
        message.push_str(": ");
        message.push_str(&current.to_string());
        if found.is_none() {
            found = current.downcast_ref::<io::Error>();
        }
        source = current.source();
    }
    let Some(io) = found else {
        return io::Error::other(message);
    };
    reworded(io, message)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn errno(errno: Errno) -> io::Error {
        io::Error::from_raw_os_error(errno.raw_os_error())
    }

    #[test]
    fn a_full_disk_under_lofty_s_error_keeps_its_kind() {
        let saved =
            lofty::error::FileEncodingError::from(io::Error::from(io::ErrorKind::StorageFull));
        let error = from_chain(&saved);
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert_eq!(class(&error), Class::Host);
    }

    #[test]
    fn a_device_read_error_is_the_host_s() {
        assert_eq!(class(&errno(Errno::IO)), Class::Host);
        let saved = lofty::error::FileEncodingError::from(errno(Errno::IO));
        assert_eq!(class(&from_chain(&saved)), Class::Host);
        let missing = io::Error::from(io::ErrorKind::NotFound);
        assert_eq!(class(&missing), Class::Internal);
    }

    #[test]
    fn a_failed_read_is_the_host_s_whatever_its_errno() {
        for error in [Errno::IO, Errno::STALE, Errno::INVAL] {
            let error = read_failed(Path::new("cover.jpg"), &errno(error));
            assert_eq!(class(&error), Class::Host, "{error}");
        }
    }

    #[test]
    fn invalid_input_alone_is_internal() {
        assert_eq!(class(&errno(Errno::INVAL)), Class::Internal);
        let saved =
            lofty::error::FileEncodingError::from(io::Error::from(io::ErrorKind::InvalidInput));
        assert_eq!(class(&from_chain(&saved)), Class::Internal);
    }

    #[test]
    fn the_payload_outranks_the_kind() {
        let full = host(io::ErrorKind::InvalidInput, "read failed");
        assert_eq!(class(&full), Class::Host);
        let caller = io::Error::new(
            io::ErrorKind::StorageFull,
            Fault::Caller("cover is not a JPEG".to_owned()),
        );
        assert_eq!(class(&caller), Class::Caller);
    }

    #[test]
    fn context_keeps_the_kind_and_the_class() {
        for (error, expected) in [
            (errno(Errno::MFILE), Class::Host),
            (errno(Errno::NFILE), Class::Host),
            (errno(Errno::IO), Class::Host),
            (errno(Errno::NOSPC), Class::Host),
            (host(io::ErrorKind::Other, "killed"), Class::Host),
            (caller("bad job"), Class::Caller),
            (errno(Errno::INVAL), Class::Internal),
            (errno(Errno::NOENT), Class::Internal),
        ] {
            let kind = error.kind();
            let message = format!("ffmpeg: {error}");
            let error = context(&error, "ffmpeg");
            assert_eq!(class(&error), expected, "{message}");
            assert_eq!(error.kind(), kind, "{message}");
            assert_eq!(error.to_string(), message);
        }
    }
}
