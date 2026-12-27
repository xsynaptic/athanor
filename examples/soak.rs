//! Damages every valid fixture at random and probes the result; `cargo xtask soak` runs it before a Symphonia upgrade
#![expect(
    clippy::disallowed_methods,
    clippy::print_stdout,
    reason = "A dev tool that reads its arguments, writes damaged files for probe to open and reports to the terminal"
)]

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::env;
use std::error::Error;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::os::unix::fs::FileExt;
use std::panic::{self, AssertUnwindSafe};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::atomic::{AtomicU64, Ordering};
use std::thread;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use athanor::{policy, probe};
use fixture_gen::{Fixture, Kind};

const DEFAULT_SECONDS: u64 = 60;
const CURRENT: &str = "current-case";
const WORKERS: usize = 6;
const SLOW: Duration = Duration::from_secs(2);
const MAX_DAMAGES: usize = 4;
const HEADER_BYTES: usize = 128;
const WIDE_HEADER_BYTES: usize = 4096;
const EXTREMES: [u32; 8] = [
    0,
    1,
    0x7fff_ffff,
    0x8000_0000,
    0xffff_fffe,
    0xffff_ffff,
    0x4000_0000,
    0x0100_0000,
];

thread_local! {
    static PANICKED_AT: RefCell<Option<String>> = const { RefCell::new(None) };
}

#[derive(Clone, Debug)]
enum Damage {
    Write { at: usize, bytes: Vec<u8> },
    Cut { length: usize },
}

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Finding {
    EscapedPanic,
    Error,
    GuardedPanic,
    Slow,
}

impl Finding {
    fn title(self) -> &'static str {
        match self {
            Self::EscapedPanic => "panic that escaped the guard",
            Self::Error => "error instead of a verdict",
            Self::GuardedPanic => "panic inside the guard",
            Self::Slow => "slower than 2 s",
        }
    }
}

struct Seen {
    count: u64,
    case: u64,
}

type Tally = BTreeMap<(Finding, String), Seen>;

struct Upload {
    fixture: Fixture,
    file: File,
    path: PathBuf,
}

struct Random(u64);

impl Random {
    fn for_case(seed: u64, case: u64) -> Self {
        Self(seed ^ case.wrapping_mul(0xd134_2543_de82_ef95))
    }

    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ (mixed >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ (mixed >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^ (mixed >> 31)
    }

    fn below(&mut self, bound: usize) -> usize {
        let bound = u64::try_from(bound.max(1)).unwrap_or(u64::MAX);
        usize::try_from(self.next() % bound).unwrap_or_default()
    }

    fn byte(&mut self) -> u8 {
        let [byte, ..] = self.next().to_le_bytes();
        byte
    }
}

fn main() -> ExitCode {
    match run() {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            println!("soak: {error}");
            ExitCode::FAILURE
        }
    }
}

fn run() -> Result<(), Box<dyn Error + Send + Sync>> {
    let (seconds, seed) = arguments()?;
    let root = Path::new(env!("CARGO_MANIFEST_DIR")).join("target/soak");
    if root.exists() {
        fs::remove_dir_all(&root)?;
    }
    println!("soak: {seconds} s on {WORKERS} threads, seed {seed}");
    // The panic hook runs even for a panic that probe catches, and nothing else says where it happened
    panic::set_hook(Box::new(|info| {
        let place = info
            .location()
            .map_or_else(|| "unknown".to_owned(), |at| short(at.file(), at.line()));
        PANICKED_AT.set(Some(place));
    }));
    let next_case = AtomicU64::new(0);
    let deadline = Instant::now() + Duration::from_secs(seconds);
    let tallies = thread::scope(|scope| {
        let workers: Vec<_> = (0..WORKERS)
            .map(|worker| {
                let (root, next_case) = (&root, &next_case);
                scope.spawn(move || work(root, worker, seed, next_case, deadline))
            })
            .collect();
        workers
            .into_iter()
            .map(|worker| {
                worker
                    .join()
                    .unwrap_or_else(|_| Err("a soak thread panicked outside a probe".into()))
            })
            .collect::<Result<Vec<_>, _>>()
    })?;
    let mut total = Tally::new();
    for tally in tallies {
        for (key, seen) in tally {
            merge(&mut total, key, seen);
        }
    }
    report(&total, next_case.into_inner(), seed, &root)?;
    Ok(())
}

fn arguments() -> Result<(u64, u64), Box<dyn Error + Send + Sync>> {
    let arguments: Vec<String> = env::args().skip(1).collect();
    let seconds = arguments
        .first()
        .map_or(Ok(DEFAULT_SECONDS), |text| text.parse())?;
    let clock = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    let seed = arguments.get(1).map_or(Ok(clock), |text| text.parse())?;
    Ok((seconds, seed))
}

fn valid_names() -> Vec<&'static str> {
    fixture_gen::entries()
        .filter(|(_, kind)| *kind == Kind::Valid)
        .map(|(name, _)| name)
        .collect()
}

fn work(
    root: &Path,
    worker: usize,
    seed: u64,
    next_case: &AtomicU64,
    deadline: Instant,
) -> Result<Tally, Box<dyn Error + Send + Sync>> {
    let directory = root.join(format!("worker-{worker}"));
    fs::create_dir_all(&directory)?;
    let mut uploads = Vec::new();
    for name in valid_names() {
        let fixture = fixture_gen::build(name)?;
        let path = directory.join(name);
        fs::write(&path, &fixture.bytes)?;
        let file = OpenOptions::new().write(true).open(&path)?;
        uploads.push(Upload {
            fixture,
            file,
            path,
        });
    }
    // A probe that aborts or is killed takes the tallies with it, but leaves this and the damaged file
    let current = File::create(directory.join(CURRENT))?;
    let mut tally = Tally::new();
    while Instant::now() < deadline {
        let case = next_case.fetch_add(1, Ordering::Relaxed);
        let mut random = Random::for_case(seed, case);
        let Some(upload) = uploads.get(random.below(uploads.len())) else {
            return Err("no valid fixtures".into());
        };
        let damages = damages(&mut random, &upload.fixture.bytes);
        apply(&upload.file, &damages)?;
        current.write_all_at(
            format!("case {case} {:<40}", upload.fixture.name).as_bytes(),
            0,
        )?;
        for (finding, place) in judge(&upload.path) {
            merge(&mut tally, (finding, place), Seen { count: 1, case });
        }
        restore(&upload.file, &upload.fixture.bytes, &damages)?;
    }
    fs::remove_dir_all(&directory)?;
    Ok(tally)
}

fn damages(random: &mut Random, original: &[u8]) -> Vec<Damage> {
    let length = original.len();
    let count = 1 + random.below(MAX_DAMAGES);
    let mut damages: Vec<Damage> = (0..count)
        .map(|_| match random.below(8) {
            0..=2 => Damage::Write {
                at: random.below(length.min(HEADER_BYTES)),
                bytes: vec![random.byte()],
            },
            3..=5 => {
                let extreme = EXTREMES
                    .get(random.below(EXTREMES.len()))
                    .copied()
                    .unwrap_or_default();
                let bytes = if random.below(2) == 0 {
                    extreme.to_be_bytes()
                } else {
                    extreme.to_le_bytes()
                };
                let span = if random.below(2) == 0 {
                    HEADER_BYTES
                } else {
                    WIDE_HEADER_BYTES
                };
                Damage::Write {
                    at: random.below(length.min(span)),
                    bytes: bytes.to_vec(),
                }
            }
            6 => {
                let at = random.below(length);
                let flipped =
                    original.get(at).copied().unwrap_or_default() ^ (1 << random.below(8));
                Damage::Write {
                    at,
                    bytes: vec![flipped],
                }
            }
            _ => Damage::Cut {
                length: random.below(length),
            },
        })
        .collect();
    // Cuts go last, because writing past the end of a cut file would pad it back out with zeros
    damages.sort_by_key(|damage| matches!(damage, Damage::Cut { .. }));
    damages
}

fn apply(file: &File, damages: &[Damage]) -> io::Result<()> {
    for damage in damages {
        match damage {
            Damage::Write { at, bytes } => file.write_all_at(bytes, *at as u64)?,
            Damage::Cut { length } => {
                let shorter = file.metadata()?.len().min(*length as u64);
                file.set_len(shorter)?;
            }
        }
    }
    Ok(())
}

// Only the damaged bytes are written back, because rewriting whole fixtures would put gigabytes on the disk each run
fn restore(file: &File, original: &[u8], damages: &[Damage]) -> io::Result<()> {
    file.set_len(original.len() as u64)?;
    for damage in damages {
        let (from, to) = match damage {
            Damage::Write { at, bytes } => (*at, at + bytes.len()),
            Damage::Cut { length } => (*length, original.len()),
        };
        let touched = original.get(from..to.min(original.len()));
        file.write_all_at(touched.unwrap_or_default(), from as u64)?;
    }
    Ok(())
}

fn judge(path: &Path) -> Vec<(Finding, String)> {
    PANICKED_AT.set(None);
    let started = Instant::now();
    let probed = panic::catch_unwind(AssertUnwindSafe(|| {
        probe::probe(path, &policy::DEFAULT).map(drop)
    }));
    let elapsed = started.elapsed();
    let panicked_at = PANICKED_AT.take();
    let mut findings = Vec::new();
    match (probed, panicked_at) {
        (Err(_), place) => {
            findings.push((Finding::EscapedPanic, place.unwrap_or_default()));
        }
        (Ok(Err(error)), _) => findings.push((Finding::Error, error.kind().to_string())),
        (Ok(Ok(())), Some(place)) => findings.push((Finding::GuardedPanic, place)),
        (Ok(Ok(())), None) => {}
    }
    if elapsed > SLOW {
        let extension = path.extension().unwrap_or_default().to_string_lossy();
        findings.push((Finding::Slow, extension.into_owned()));
    }
    findings
}

fn merge(tally: &mut Tally, key: (Finding, String), seen: Seen) {
    if let Some(known) = tally.get_mut(&key) {
        known.count += seen.count;
        known.case = known.case.min(seen.case);
        return;
    }
    tally.insert(key, seen);
}

fn short(file: &str, line: u32) -> String {
    let (_, tail) = file.rsplit_once("/src/").unwrap_or(("", file));
    let package = file
        .strip_suffix(&format!("/src/{tail}"))
        .and_then(|folder| folder.rsplit('/').next())
        .unwrap_or_default();
    format!("{package} {tail}:{line}")
}

fn report(
    tally: &Tally,
    cases: u64,
    seed: u64,
    root: &Path,
) -> Result<(), Box<dyn Error + Send + Sync>> {
    println!("soak: {cases} cases");
    for finding in [
        Finding::EscapedPanic,
        Finding::Error,
        Finding::GuardedPanic,
        Finding::Slow,
    ] {
        let found: Vec<_> = tally
            .iter()
            .filter(|((kind, _), _)| *kind == finding)
            .collect();
        println!("{}: {}", finding.title(), found.len());
        for ((_, place), seen) in found {
            println!("  {place}: {} cases", seen.count);
            println!("    {}", keep(seen.case, seed, root)?);
        }
    }
    println!("soak: the files named above are in target/soak");
    Ok(())
}

fn keep(case: u64, seed: u64, root: &Path) -> Result<String, Box<dyn Error + Send + Sync>> {
    let mut random = Random::for_case(seed, case);
    let names = valid_names();
    let name = names
        .get(random.below(names.len()))
        .ok_or("no valid fixtures")?;
    let bytes = fixture_gen::build(name)?.bytes;
    let damages = damages(&mut random, &bytes);
    let kept = format!("case-{case}-{name}");
    let path = root.join(&kept);
    fs::write(&path, &bytes)?;
    apply(&OpenOptions::new().write(true).open(&path)?, &damages)?;
    Ok(format!("{kept} {damages:?}"))
}
