use std::io::{self, Write};
use std::time::Instant;

use schemars::JsonSchema;
use serde::Serialize;

#[derive(Serialize, JsonSchema, Clone, Copy, Debug)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Stage {
    Probe,
    Base,
    Measure,
    Stream,
    Album,
    Derive,
}

#[derive(Serialize, JsonSchema, Debug)]
#[serde(tag = "event", rename_all = "snake_case")]
pub(crate) enum Event {
    StageStarted { stage: Stage },
    StageFinished { stage: Stage, seconds: f64 },
}

pub(crate) fn stage<T>(stage: Stage, work: impl FnOnce() -> io::Result<T>) -> io::Result<T> {
    emit(&Event::StageStarted { stage });
    let started = Instant::now();
    let done = work()?;
    emit(&Event::StageFinished {
        stage,
        seconds: started.elapsed().as_secs_f64(),
    });
    Ok(done)
}

// Progress is advisory, so a closed stdout is logged rather than failing the job
fn emit(event: &Event) {
    let mut line = match serde_json::to_vec(event) {
        Ok(line) => line,
        Err(error) => {
            tracing::error!(%error, "progress event did not serialize");
            return;
        }
    };
    line.push(b'\n');
    if let Err(error) = print(&line) {
        tracing::warn!(%error, "progress event not written");
    }
}

// Progress lines, or the one document of `schema` or `recipes`, which emit no progress
pub(crate) fn print(bytes: &[u8]) -> io::Result<()> {
    #[expect(
        clippy::disallowed_methods,
        reason = "This is stdout's one writer the ban points to"
    )]
    let mut stdout = io::stdout().lock();
    stdout.write_all(bytes).and_then(|()| stdout.flush())
}
