use std::io::{self, BufWriter, Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::{Command, ExitStatus, Stdio};
use std::thread;

use crate::fault;

// Feeds stdin on this thread while stdout and stderr drain on others, so no pipe fills and deadlocks
pub(crate) fn run_piped<T: Send>(
    program: &str,
    args: &[String],
    feed: impl FnOnce(&mut dyn Write) -> io::Result<()>,
    drain: impl FnOnce(&mut dyn Read) -> io::Result<T> + Send,
) -> io::Result<(T, String)> {
    #[expect(
        clippy::disallowed_methods,
        reason = "This is the subprocess module the ban points to"
    )]
    let mut command = Command::new(program);
    let mut child = command
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| io::Error::new(error.kind(), format!("{program}: {error}")))?;
    let (Some(stdin), Some(mut stdout), Some(mut stderr)) =
        (child.stdin.take(), child.stdout.take(), child.stderr.take())
    else {
        return Err(io::Error::other("child pipes missing"));
    };

    let (written, drained, errors) = thread::scope(|scope| {
        let drained = scope.spawn(move || drain(&mut stdout));
        let errors = scope.spawn(move || {
            let mut text = String::new();
            stderr.read_to_string(&mut text).map(|_| text)
        });
        let mut writer = BufWriter::with_capacity(1 << 20, stdin);
        let written = feed(&mut writer).and_then(|()| writer.flush());
        drop(writer);
        (
            written,
            drained
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("stdout reader panicked"))),
            errors
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("stderr reader panicked"))),
        )
    });
    let status = child.wait()?;
    let errors = errors.unwrap_or_default();
    if !status.success() {
        return Err(exited(program, status, &errors));
    }
    written?;
    Ok((drained?, errors))
}

// Reads stdout on the calling thread, so the reader may feed another child's stdin
pub(crate) fn run_reading<T>(
    program: &str,
    args: &[String],
    read: impl FnOnce(&mut dyn Read) -> io::Result<T>,
) -> io::Result<(T, String)> {
    #[expect(
        clippy::disallowed_methods,
        reason = "This is the subprocess module the ban points to"
    )]
    let mut command = Command::new(program);
    let mut child = command
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| io::Error::new(error.kind(), format!("{program}: {error}")))?;
    let (Some(mut stdout), Some(mut stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(io::Error::other("child pipes missing"));
    };
    let (read, errors) = thread::scope(|scope| {
        let errors = scope.spawn(move || {
            let mut text = String::new();
            stderr.read_to_string(&mut text).map(|_| text)
        });
        let read = read(&mut stdout);
        drop(stdout);
        (
            read,
            errors
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("stderr reader panicked"))),
        )
    });
    let status = child.wait()?;
    let errors = errors.unwrap_or_default();
    if !status.success() {
        return Err(exited(program, status, &errors));
    }
    Ok((read?, errors))
}

// ffmpeg prints the strerror of the write that failed
const FULL_DISK: [(&str, io::ErrorKind); 2] = [
    ("No space left on device", io::ErrorKind::StorageFull),
    ("Disk quota exceeded", io::ErrorKind::QuotaExceeded),
];

// ffmpeg ignores SIGPIPE, so a signal is the kernel's or the caller's doing, never a pipe the tool closed
fn exited(program: &str, status: ExitStatus, stderr: &str) -> io::Error {
    let errors = stderr.trim();
    if let Some(signal) = status.signal() {
        return fault::host(
            io::ErrorKind::Other,
            format!("{program} killed by signal {signal}: {errors}"),
        );
    }
    for (text, kind) in FULL_DISK {
        if errors.contains(text) {
            return io::Error::new(kind, format!("{program} exited with {status}: {errors}"));
        }
    }
    io::Error::other(format!("{program} exited with {status}: {errors}"))
}

pub(crate) struct Finished {
    status: ExitStatus,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: String,
}

impl Finished {
    pub(crate) fn succeeded(&self) -> bool {
        self.status.success()
    }

    pub(crate) fn failure(&self, program: &str) -> io::Error {
        exited(program, self.status, &self.stderr)
    }
}

// A non-zero exit is the caller's to judge
pub(crate) fn run(program: &str, args: &[String]) -> io::Result<Finished> {
    #[expect(
        clippy::disallowed_methods,
        reason = "This is the subprocess module the ban points to"
    )]
    let mut command = Command::new(program);
    let output = command
        .args(args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| io::Error::new(error.kind(), format!("{program}: {error}")))?;
    Ok(Finished {
        status: output.status,
        stdout: output.stdout,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

pub(crate) fn version(program: &str, flag: &str) -> String {
    let Ok(finished) = run(program, &[flag.to_owned()]) else {
        return format!("{program} unknown");
    };
    let text = String::from_utf8_lossy(&finished.stdout).into_owned() + &finished.stderr;
    let line = text.lines().next().unwrap_or_default();
    line.split(" Copyright")
        .next()
        .unwrap_or(line)
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::fake_ffmpeg;

    fn fake(mode: &str) -> (PathBuf, Vec<String>) {
        let args = ["-i", "base.mp4", "-f", "f32le", "pipe:1"].map(str::to_owned);
        let program = fake_ffmpeg::directory().join(format!("ffmpeg-{mode}"));
        (program, args.to_vec())
    }

    fn reading(mode: &str) -> io::Error {
        let (program, args) = fake(mode);
        let program = program.to_string_lossy();
        run_reading(&program, &args, |stdout| io::copy(stdout, &mut io::sink()))
            .err()
            .unwrap_or_else(|| panic!("{mode}: succeeded"))
    }

    #[test]
    fn a_child_that_fails_on_its_own_is_the_tool_s_fault() {
        let error = reading("exit");
        assert!(!fault::is_host(&error), "{error}");
        assert!(error.to_string().contains("conversion failed"), "{error}");
    }

    #[test]
    fn a_child_the_kernel_killed_or_a_full_disk_is_the_host_s() {
        let killed = reading("killed");
        assert!(fault::is_host(&killed), "{killed}");
        let full = reading("enospc");
        assert_eq!(full.kind(), io::ErrorKind::StorageFull, "{full}");
        assert!(fault::is_host(&full), "{full}");
    }

    // ffmpeg reports the broken pipe and exits 1, which names the reader that stopped rather than the host
    #[test]
    fn a_reader_that_stops_early_is_the_tool_s_fault() {
        let (program, args) = fake("flood");
        let program = program.to_string_lossy();
        let error = run_reading(&program, &args, |stdout| {
            let mut head = [0_u8; 1024];
            stdout.read_exact(&mut head)
        })
        .err()
        .unwrap_or_else(|| panic!("succeeded"));
        assert!(!fault::is_host(&error), "{error}");
    }

    #[test]
    fn a_fed_child_killed_mid_feed_is_the_host_s() {
        let (program, mut args) = fake("killed");
        args.extend(["-i", "pipe:0"].map(str::to_owned));
        let program = program.to_string_lossy();
        let error = run_piped(
            &program,
            &args,
            |stdin| stdin.write_all(&vec![0_u8; 16 << 20]),
            |stdout| io::copy(stdout, &mut io::sink()),
        )
        .err()
        .unwrap_or_else(|| panic!("succeeded"));
        assert!(fault::is_host(&error), "{error}");
    }
}
