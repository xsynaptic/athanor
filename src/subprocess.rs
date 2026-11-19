use std::io::{self, BufWriter, Read, Write};
use std::process::{Command, Stdio};
use std::thread;

// Feeds stdin on this thread while stdout and stderr drain on others, so no pipe fills and deadlocks
// Returns the drained output with the child's stderr, which some filters report into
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
        return Err(io::Error::other(format!(
            "{program} exited with {status}: {}",
            errors.trim()
        )));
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
        return Err(io::Error::other(format!(
            "{program} exited with {status}: {}",
            errors.trim()
        )));
    }
    Ok((read?, errors))
}

pub(crate) struct Finished {
    pub(crate) succeeded: bool,
    pub(crate) stdout: Vec<u8>,
    pub(crate) stderr: String,
}

// For tools that read the base by path; a non-zero exit is the caller's to judge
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
        succeeded: output.status.success(),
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
