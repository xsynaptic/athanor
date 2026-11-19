use std::io::{self, BufWriter, Read, Write};
use std::process::{Command, Stdio};
use std::thread;

// Feeds stdin on this thread while stdout and stderr drain on others, so no pipe fills and deadlocks
pub(crate) fn run_piped<T: Send>(
    program: &str,
    args: &[String],
    feed: impl FnOnce(&mut dyn Write) -> io::Result<()>,
    drain: impl FnOnce(&mut dyn Read) -> io::Result<T> + Send,
) -> io::Result<T> {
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
    drained
}
