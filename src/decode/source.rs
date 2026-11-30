use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::{Arc, OnceLock};

use symphonia::core::io::MediaSource;

use crate::fault;

pub(super) trait ReadAt: Send + Sync {
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize>;
}

impl ReadAt for File {
    fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
        FileExt::read_at(self, buffer, offset)
    }
}

// Symphonia drops some read errors, so the first one is kept here for decode to check
#[derive(Clone, Default)]
pub(super) struct ReadFailure(Arc<OnceLock<(io::ErrorKind, String)>>);

impl ReadFailure {
    pub(super) fn check(&self) -> io::Result<()> {
        match self.0.get() {
            Some((kind, message)) => Err(fault::host(*kind, message.as_str())),
            None => Ok(()),
        }
    }

    fn record(&self, error: &io::Error) -> io::Error {
        let (kind, message) = self
            .0
            .get_or_init(|| (error.kind(), format!("read failed: {error}")));
        fault::host(*kind, message.as_str())
    }
}

// The upload chooses where Symphonia seeks, and filesystems disagree on how far a seek may go, so none reaches the OS
pub(crate) struct Source<Device> {
    device: Device,
    length: u64,
    position: u64,
    failure: ReadFailure,
}

impl Source<File> {
    pub(crate) fn open(path: &Path) -> io::Result<Self> {
        let file = File::open(path).map_err(|error| fault::context(&error, path.display()))?;
        Self::of(file)
    }

    pub(crate) fn of(file: File) -> io::Result<Self> {
        let length = file.metadata()?.len();
        Ok(Self::new(file, length))
    }
}

impl<Device> Source<Device> {
    pub(super) fn new(device: Device, length: u64) -> Self {
        Self {
            device,
            length,
            position: 0,
            failure: ReadFailure::default(),
        }
    }

    pub(crate) fn length(&self) -> u64 {
        self.length
    }

    pub(super) fn failure(&self) -> ReadFailure {
        self.failure.clone()
    }
}

impl<Device: ReadAt> Read for Source<Device> {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        // Reading on past a failed read would lose its audio without a trace
        self.failure.check()?;
        let left = usize::try_from(self.length.saturating_sub(self.position)).unwrap_or(usize::MAX);
        let room = left.min(buffer.len());
        let wanted = buffer.get_mut(..room).unwrap_or_default();
        if wanted.is_empty() {
            return Ok(0);
        }
        loop {
            match self.device.read_at(wanted, self.position) {
                Ok(read) => {
                    self.position += read as u64;
                    return Ok(read);
                }
                // Symphonia retries an interrupted read on only some of its paths
                Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
                Err(error) => return Err(self.failure.record(&error)),
            }
        }
    }
}

impl<Device> Seek for Source<Device> {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let position = match to {
            SeekFrom::Start(position) => Some(position),
            SeekFrom::Current(offset) => self.position.checked_add_signed(offset),
            SeekFrom::End(offset) => self.length.checked_add_signed(offset),
        };
        let Some(position) = position else {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "seek to a negative or overflowing position",
            ));
        };
        self.position = position;
        Ok(position)
    }
}

impl<Device: ReadAt> MediaSource for Source<Device> {
    fn is_seekable(&self) -> bool {
        true
    }

    fn byte_len(&self) -> Option<u64> {
        Some(self.length)
    }
}

#[cfg(test)]
pub(super) mod tests {
    use std::sync::atomic::{AtomicUsize, Ordering};

    use rustix::io::Errno;

    use super::*;
    use crate::fault::Class;

    pub(in crate::decode) struct FailsOnce {
        bytes: Vec<u8>,
        at: u64,
        error: io::ErrorKind,
        pub(in crate::decode) failures: Arc<AtomicUsize>,
    }

    impl FailsOnce {
        pub(in crate::decode) fn new(bytes: &[u8], at: u64, error: io::ErrorKind) -> Self {
            Self {
                bytes: bytes.to_vec(),
                at,
                error,
                failures: Arc::default(),
            }
        }
    }

    impl ReadAt for FailsOnce {
        fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
            let covers = (offset..offset + buffer.len() as u64).contains(&self.at);
            if covers && self.failures.load(Ordering::Relaxed) == 0 {
                self.failures.fetch_add(1, Ordering::Relaxed);
                return Err(self.error.into());
            }
            self.bytes.read_at(buffer, offset)
        }
    }

    // Fails past the end, as a filesystem does past its largest file
    impl ReadAt for Vec<u8> {
        fn read_at(&self, buffer: &mut [u8], offset: u64) -> io::Result<usize> {
            let end = offset.checked_add(buffer.len() as u64);
            if offset >= self.len() as u64 || end.is_none_or(|end| end > self.len() as u64) {
                return Err(io::Error::from_raw_os_error(Errno::INVAL.raw_os_error()));
            }
            let from = usize::try_from(offset).map_err(io::Error::other)?;
            buffer.copy_from_slice(&self[from..from + buffer.len()]);
            Ok(buffer.len())
        }
    }

    fn source(bytes: &[u8]) -> Source<Vec<u8>> {
        Source::new(bytes.to_vec(), bytes.len() as u64)
    }

    #[test]
    fn positions_follow_io_cursor() {
        let bytes = [1_u8, 2, 3, 4, 5];
        let mut source = source(&bytes);
        let mut cursor = io::Cursor::new(bytes);
        for to in [
            SeekFrom::Start(3),
            SeekFrom::Current(-2),
            SeekFrom::Current(-2),
            SeekFrom::End(-1),
            SeekFrom::End(-6),
            SeekFrom::End(1),
            SeekFrom::Start(1 << 44),
            SeekFrom::Start((1 << 63) + 5),
            SeekFrom::Current(i64::MAX),
            SeekFrom::Current(i64::MAX),
            SeekFrom::Start(u64::MAX),
            SeekFrom::Current(1),
            SeekFrom::Current(i64::MIN),
            SeekFrom::Start(1),
        ] {
            let [ours, theirs] = [source.seek(to), cursor.seek(to)]
                .map(|sought| sought.map_err(|error| (error.kind(), error.raw_os_error())));
            assert_eq!(ours, theirs, "{to:?}");
            let mut read = [[0_u8; 2]; 2];
            let [ours, theirs] = &mut read;
            assert_eq!(
                source.read(ours).unwrap(),
                cursor.read(theirs).unwrap(),
                "{to:?}"
            );
            assert_eq!(read[0], read[1], "{to:?}");
        }
        assert!(source.failure.check().is_ok());
    }

    #[test]
    fn the_length_at_open_bounds_every_read() {
        let mut source = Source::new(vec![1_u8, 2, 3, 4, 5], 3);
        let mut read = Vec::new();
        source.read_to_end(&mut read).unwrap();
        assert_eq!(read, [1, 2, 3]);
        assert_eq!(source.byte_len(), Some(3));
        source.seek(SeekFrom::Start(4)).unwrap();
        assert_eq!(source.read(&mut [0; 2]).unwrap(), 0);
    }

    #[test]
    fn an_interrupted_read_is_retried() {
        let device = FailsOnce::new(&[1, 2, 3], 0, io::ErrorKind::Interrupted);
        let failures = Arc::clone(&device.failures);
        let mut source = Source::new(device, 3);
        let mut read = [0_u8; 3];
        assert_eq!(source.read(&mut read).unwrap(), 3);
        assert_eq!(read, [1, 2, 3]);
        assert_eq!(failures.load(Ordering::Relaxed), 1);
        assert!(source.failure.check().is_ok());
    }

    #[test]
    fn a_device_that_recovers_is_not_read_again() {
        let device = FailsOnce::new(&[1, 2, 3, 4], 2, io::ErrorKind::ConnectionReset);
        let mut source = Source::new(device, 4);
        let failure = source.failure();
        source.read_exact(&mut [0; 2]).unwrap();
        assert!(failure.check().is_ok());
        for position in [2, 2, 0, 9] {
            source.seek(SeekFrom::Start(position)).unwrap();
            let error = source.read(&mut [0; 1]).unwrap_err();
            assert_eq!(error.kind(), io::ErrorKind::ConnectionReset);
            assert_eq!(fault::class(&error), Class::Host, "{error}");
        }
        let recorded = failure.check().unwrap_err();
        assert_eq!(fault::class(&recorded), Class::Host, "{recorded}");
    }
}
