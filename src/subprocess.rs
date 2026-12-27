use std::io::{self, BufWriter, Read, Write};
use std::os::unix::process::ExitStatusExt;
use std::process::{Child, ChildStderr, ChildStdout, Command, ExitStatus, Stdio};
use std::thread;

use signal_hook::consts;

use crate::fault::{self, Class};

// Feeds stdin on this thread while stdout and stderr drain on others, so no pipe fills and deadlocks
pub(crate) fn run_piped<T: Send>(
    program: &str,
    args: &[String],
    feed: impl FnOnce(&mut dyn Write) -> io::Result<()>,
    drain: impl FnOnce(&mut dyn Read) -> io::Result<T> + Send,
) -> io::Result<(T, String)> {
    let mut child = spawn(program, args, Stdio::piped())?;
    let stdin = child.stdin.take().ok_or_else(pipes_missing)?;
    attend(program, child, |mut stdout| {
        thread::scope(|scope| {
            let drained = scope.spawn(move || drain(&mut stdout));
            let mut writer = BufWriter::with_capacity(1 << 20, stdin);
            let written = feed(&mut writer).and_then(|()| writer.flush());
            drop(writer);
            let drained = drained
                .join()
                .unwrap_or_else(|_| Err(io::Error::other("stdout reader panicked")));
            (written, drained)
        })
    })
}

// Reads stdout on the calling thread, so the reader may feed another child's stdin
pub(crate) fn run_reading<T>(
    program: &str,
    args: &[String],
    read: impl FnOnce(&mut dyn Read) -> io::Result<T>,
) -> io::Result<(T, String)> {
    let child = spawn(program, args, Stdio::null())?;
    attend(program, child, |mut stdout| (Ok(()), read(&mut stdout)))
}

fn command(program: &str, args: &[String]) -> Command {
    #[expect(
        clippy::disallowed_methods,
        reason = "This is the subprocess module the ban points to"
    )]
    let mut command = Command::new(program);
    command.args(args);
    command
}

fn spawn(program: &str, args: &[String], stdin: Stdio) -> io::Result<Child> {
    command(program, args)
        .stdin(stdin)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .map_err(|error| fault::context(&error, program))
}

fn pipes_missing() -> io::Error {
    io::Error::other("child pipes missing")
}

// `exchange` must drop stdout, or a child still writing to it never closes the stderr joined below
fn attend<T>(
    program: &str,
    mut child: Child,
    exchange: impl FnOnce(ChildStdout) -> (io::Result<()>, io::Result<T>),
) -> io::Result<(T, String)> {
    let (Some(stdout), Some(stderr)) = (child.stdout.take(), child.stderr.take()) else {
        return Err(pipes_missing());
    };
    let ((written, drained), log) = thread::scope(|scope| {
        let log = scope.spawn(move || read_log(stderr));
        let exchanged = exchange(stdout);
        let log = log
            .join()
            .unwrap_or_else(|_| Err(io::Error::other("stderr reader panicked")));
        (exchanged, log)
    });
    let status = child.wait()?;
    // A child whose input was cut off exits badly too, and its exit hides the read that failed
    let starved = written
        .as_ref()
        .is_err_and(|error| fault::class(error) == Class::Host);
    if !starved && !status.success() {
        return Err(exited(program, status, log.as_deref().unwrap_or_default()));
    }
    written?;
    Ok((drained?, log?))
}

// ffmpeg cuts a long tag at 255 bytes, so its log is not always UTF-8
fn read_log(mut stderr: ChildStderr) -> io::Result<String> {
    let mut log = Vec::new();
    stderr.read_to_end(&mut log)?;
    Ok(String::from_utf8_lossy(&log).into_owned())
}

// ffmpeg prints the strerror of the write that failed
const FULL_DISK: [(&str, io::ErrorKind); 2] = [
    ("No space left on device", io::ErrorKind::StorageFull),
    ("Disk quota exceeded", io::ErrorKind::QuotaExceeded),
];

// A retry would crash the same way; SIGBUS is left out because it usually means a page could not be read from disk
const CRASHES: [i32; 6] = [
    consts::SIGABRT,
    consts::SIGFPE,
    consts::SIGILL,
    consts::SIGSEGV,
    consts::SIGSYS,
    consts::SIGTRAP,
];

// ffmpeg ignores SIGPIPE, so any other signal is the kernel's or the caller's doing, never a pipe the tool closed
fn exited(program: &str, status: ExitStatus, stderr: &str) -> io::Error {
    let errors = stderr.trim();
    if let Some(signal) = status.signal() {
        if CRASHES.contains(&signal) {
            return io::Error::other(format!("{program} crashed on signal {signal}: {errors}"));
        }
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
    let output = command(program, args)
        .stdin(Stdio::null())
        .output()
        .map_err(|error| fault::context(&error, program))?;
    Ok(Finished {
        status: output.status,
        stdout: output.stdout,
        stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
    })
}

pub(crate) fn version(program: &str, flag: &str) -> io::Result<String> {
    let finished = run(program, &[flag.to_owned()])?;
    if !finished.succeeded() {
        return Err(finished.failure(program));
    }
    let text = String::from_utf8_lossy(&finished.stdout).into_owned() + &finished.stderr;
    let line = text.lines().next().unwrap_or_default();
    Ok(line
        .split(" Copyright")
        .next()
        .unwrap_or(line)
        .trim()
        .to_owned())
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
    fn a_program_that_does_not_spawn_has_no_version() {
        let missing = fake_ffmpeg::directory().join("no-such-analyzer");
        let error = version(&missing.to_string_lossy(), "-version").unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::NotFound, "{error}");
    }

    #[test]
    fn a_program_that_exits_badly_has_no_version() {
        for (mode, expected) in [("exit", Class::Internal), ("killed", Class::Host)] {
            let (program, _) = fake(mode);
            let version = version(&program.to_string_lossy(), "-version");
            let class = version.as_ref().err().map(fault::class);
            assert_eq!(class, Some(expected), "{mode}: {version:?}");
        }
    }

    #[test]
    fn a_signal_is_the_host_s_unless_the_child_raised_it_by_crashing() {
        for (signal, expected) in [
            (consts::SIGABRT, Class::Internal),
            (consts::SIGFPE, Class::Internal),
            (consts::SIGILL, Class::Internal),
            (consts::SIGSEGV, Class::Internal),
            (consts::SIGSYS, Class::Internal),
            (consts::SIGTRAP, Class::Internal),
            (consts::SIGBUS, Class::Host),
            (consts::SIGHUP, Class::Host),
            (consts::SIGINT, Class::Host),
            (consts::SIGKILL, Class::Host),
            (consts::SIGTERM, Class::Host),
            (consts::SIGXCPU, Class::Host),
        ] {
            let error = exited("keydetect", ExitStatus::from_raw(signal), "");
            assert_eq!(fault::class(&error), expected, "{error}");
        }
        let error = exited("keydetect", ExitStatus::from_raw(1 << 8), "");
        assert_eq!(fault::class(&error), Class::Internal, "{error}");
    }

    #[test]
    fn a_child_that_fails_on_its_own_is_the_tool_s_fault() {
        let error = reading("exit");
        assert_eq!(fault::class(&error), Class::Internal, "{error}");
        assert!(error.to_string().contains("conversion failed"), "{error}");
    }

    #[test]
    fn a_child_the_kernel_killed_or_a_full_disk_is_the_host_s() {
        let killed = reading("killed");
        assert_eq!(fault::class(&killed), Class::Host, "{killed}");
        let full = reading("enospc");
        assert_eq!(full.kind(), io::ErrorKind::StorageFull, "{full}");
        assert_eq!(fault::class(&full), Class::Host, "{full}");
    }

    fn piped<T: Send>(
        mode: &str,
        feed: impl FnOnce(&mut dyn Write) -> io::Result<()>,
        drain: impl FnOnce(&mut dyn Read) -> io::Result<T> + Send,
    ) -> io::Result<(T, String)> {
        let (program, mut args) = fake(mode);
        args.extend(["-i", "pipe:0"].map(str::to_owned));
        run_piped(&program.to_string_lossy(), &args, feed, drain)
    }

    fn first_kilobyte(stdout: &mut dyn Read) -> io::Result<()> {
        stdout.read_exact(&mut [0; 1024])
    }

    // ffmpeg reports the broken pipe and exits 1, which names the reader that stopped rather than the host
    #[test]
    fn a_reader_that_stops_early_is_the_tool_s_fault() {
        let (program, args) = fake("flood");
        let read = run_reading(&program.to_string_lossy(), &args, first_kilobyte);
        let fed = piped("flood", |_| Ok(()), first_kilobyte);
        for ended in [read, fed] {
            let error = ended.unwrap_err();
            assert_eq!(fault::class(&error), Class::Internal, "{error}");
            assert!(error.to_string().contains("av_interleaved"), "{error}");
        }
    }

    #[test]
    fn a_log_cut_inside_a_character_keeps_its_text() {
        let (program, args) = fake("cut-character");
        let read = run_reading(&program.to_string_lossy(), &args, |stdout| {
            io::copy(stdout, &mut io::sink())
        });
        let fed = piped(
            "cut-character",
            |_| Ok(()),
            |stdout| io::copy(stdout, &mut io::sink()),
        );
        for ended in [read, fed] {
            let (_, log) = ended.unwrap();
            assert!(log.contains("Number of samples: 1"), "{log:?}");
        }
    }

    #[test]
    fn a_feed_the_host_stopped_outranks_the_child_s_exit() {
        let failed = piped(
            "exit",
            |_| Err(fault::host(io::ErrorKind::Other, "read failed")),
            |stdout| io::copy(stdout, &mut io::sink()),
        );
        let error = failed.unwrap_err();
        assert_eq!(fault::class(&error), Class::Host, "{error}");
        let failed = piped(
            "exit",
            |_| Err(io::Error::other("base decodes to float samples")),
            |stdout| io::copy(stdout, &mut io::sink()),
        );
        let error = failed.unwrap_err();
        assert!(error.to_string().contains("conversion failed"), "{error}");
    }

    #[test]
    fn a_fed_child_killed_mid_feed_is_the_host_s() {
        let killed = piped(
            "killed",
            |stdin| stdin.write_all(&vec![0_u8; 16 << 20]),
            |stdout| io::copy(stdout, &mut io::sink()),
        );
        let error = killed.unwrap_err();
        assert_eq!(fault::class(&error), Class::Host, "{error}");
    }
}
