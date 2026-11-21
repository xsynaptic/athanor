use std::error::Error;
use std::fmt;
use std::io;

use rustix::io::Errno;

// The box's state, not the file's or the code's: a read the device failed, a child the kernel killed
#[derive(Debug)]
struct HostFault(String);

impl fmt::Display for HostFault {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl Error for HostFault {}

pub(crate) fn host(kind: io::ErrorKind, message: impl Into<String>) -> io::Error {
    io::Error::new(kind, HostFault(message.into()))
}

// Exits 75, so etherloom retries it on another run rather than filing a bug
#[must_use]
pub(crate) fn is_host(error: &io::Error) -> bool {
    if error
        .get_ref()
        .is_some_and(<dyn Error + Send + Sync + 'static>::is::<HostFault>)
    {
        return true;
    }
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

// lofty wraps the `io::Error` it hit, so the kind is taken from its source chain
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
    if is_host(io) {
        return host(io.kind(), message);
    }
    io::Error::new(io.kind(), message)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_full_disk_under_lofty_s_error_keeps_its_kind() {
        let saved =
            lofty::error::FileEncodingError::from(io::Error::from(io::ErrorKind::StorageFull));
        let error = from_chain(&saved);
        assert_eq!(error.kind(), io::ErrorKind::StorageFull);
        assert!(is_host(&error));
    }

    #[test]
    fn a_device_read_error_is_the_host_s() {
        let read = io::Error::from_raw_os_error(Errno::IO.raw_os_error());
        assert!(is_host(&read));
        let saved = lofty::error::FileEncodingError::from(read);
        assert!(is_host(&from_chain(&saved)));
        assert!(!is_host(&io::Error::from(io::ErrorKind::NotFound)));
    }
}
