use std::io;
use std::sync::atomic::{AtomicBool, Ordering};

use signal_hook::consts::SIGTERM;

static REQUESTED: AtomicBool = AtomicBool::new(false);

pub(crate) fn install() -> io::Result<()> {
    signal_hook::flag::register(SIGTERM, &REQUESTED).map(drop)
}

#[must_use]
pub(crate) fn requested() -> bool {
    REQUESTED.load(Ordering::SeqCst)
}

pub(crate) fn check() -> io::Result<()> {
    if requested() {
        return Err(io::Error::other("cancelled by SIGTERM"));
    }
    Ok(())
}
