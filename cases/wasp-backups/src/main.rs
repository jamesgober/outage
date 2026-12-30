//! The crash scenario of wasp's backup passes, run on outage's kernel
//! backend.
//!
//! ```text
//! wasp-backups-case dry [--sealed] [--from old|unreadable|aside] [--stop-after N] [--twice]
//!                       [--plant half-good|missing-file] [DIR]
//! wasp-backups-case kernel --fs ext4|xfs --work DIR --mount DIR [--sealed]
//!                          [--from old|unreadable|aside|restore|stop|upgrade|upgrade-stop|upgrade-back] [--subsets N] [--block BYTES]
//!                          [--second N] [--failures FILE] [--keep-going]
//! ```
//!
//! A site with accounts, posts and originals, and backup passes
//! (`back_up_once`, as the running site makes them) into one folder, with
//! more of each between the passes. `--from` starts the folder another
//! way first: `old` with a backup from before the passes marked their
//! folder, `unreadable` with such a backup that can't be read (one of its
//! files gone, which is not damage), `aside` with five copies set aside.
//!
//! On every crash state, two legs. The restore leg reads the backup folder
//! as the cut left it: `wasp restore --verify`, then `wasp restore` into a
//! new folder off the device. The start leg opens the site again and runs
//! the next pass, which must finish, and restores that. The folder's
//! README says what each checks.
//!
//! `dry` runs the workload in a plain directory and the check once on what
//! it left (`--twice`: a second time on what the first left). `kernel`
//! runs it on a real file system over `dm-log-writes`; it needs Linux, root
//! or passwordless `sudo`, and the `dm-log-writes` module. With
//! `--failures FILE`, the report of a crash state that fails goes to that
//! file and only the fact is printed. With `--keep-going`, a state that
//! fails the check is noted and the run goes on to every other state; at
//! the end each kind of failure goes to the report, with where its cuts
//! fell and how many checks it failed, and the run fails.

// Built on the earlier build, only what makes and opens its site is used.
#![cfg_attr(feature = "earlier", allow(dead_code))]

use std::{
    collections::{BTreeMap, BTreeSet},
    env,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use outage::{
    Acks, Budget, Outage,
    kernel::{FileSystem, Kernel},
};
use wasp::{
    backup::Blobs,
    blob::{BlobKeys, LocalFiles, Objects, ReadObjects},
    content::{Content, ContentStore, Draft, Kind, Manifest, Meta, Publish},
    nex::{Added, NexAuth, NexDb, NexStore},
    originals::{DiskGuard, OriginalKey, OriginalRecords, OriginalStores, Originals},
};

mod earlier;
mod held;
mod stop;
#[cfg(not(feature = "earlier"))]
mod upgrade;

#[cfg(not(feature = "earlier"))]
use earlier::{IN_OLD_BACKUP, MADE};

const USAGE: &str =
    "usage: wasp-backups-case dry [--sealed] [--from old|unreadable|aside|restore|stop|upgrade|upgrade-stop|upgrade-back] \
[--stop-after N] [--twice] [--plant NAME] [--big-old] [--strict-restore] [--read-only-restore] [--earlier EXE] [--back EXE] [--keep-going] [DIR]
       wasp-backups-case race [--sealed] [--rounds N] [--strict-race] [--no-readers] [--trace] [DIR]
       wasp-backups-case kernel --fs ext4|xfs --work DIR --mount DIR [--sealed] \
[--from old|unreadable|aside|restore|stop|upgrade|upgrade-stop|upgrade-back] [--subsets N] [--block BYTES] [--second N] [--failures FILE] \
[--strict-restore] [--read-only-restore] [--earlier EXE] [--back EXE] [--keep-going]
       wasp-backups-case held [--restore] [--sealed] [DIR]
       wasp-backups-case kill [--sealed] [--from stop|upgrade-stop|upgrade-step] [--earlier EXE] \
[--points N] [--first-only] [--in-db-step] [--after-stop CMD] \
[--then-restart] [--term-after MS] \
[--after-upgrade CMD] [--failures FILE] [DIR]";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let outcome = match args.first().map(String::as_str) {
        Some("dry") => dry(&args[1..]),
        Some("kernel") => Options::parse(&args[1..]).and_then(|o| kernel(&o)),
        Some("race") => race(&args[1..]),
        Some("held") if args.iter().any(|a| a == "--restore") => held::held_restore(&args[1..]),
        Some("held") => held::held(&args[1..]),
        Some("held-restore") => held::restore_child(&args[1..]),
        Some("held-site") => held::site(&args[1..]),
        Some("kill") => stop::kill(&args[1..]),
        Some("kill-site") => stop::site(&args[1..]),
        Some("earlier-make") => earlier::make(&args[1..]),
        Some("earlier-open") => earlier::open(&args[1..]),
        Some("earlier-back") => earlier::back(&args[1..]),
        #[cfg(not(feature = "earlier"))]
        Some("back-restore") => upgrade::back_restore(&args[1..]),
        #[cfg(not(feature = "earlier"))]
        Some("pass") => upgrade::pass_once(&args[1..]),
        Some("log") => block_log(&args[1..]),
        Some("log-rule") => log_rule(args.get(1).is_some_and(|a| a == "--sealed")),
        _ => Err(USAGE.to_owned()),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

// ----- how the folder starts ----------------------------------------------------

/// How the backup folder starts.
static FROM: AtomicU8 = AtomicU8::new(PLAIN);
/// Empty: the passes make it.
const PLAIN: u8 = 0;
/// A backup from before marks (a release before them made it).
const OLD: u8 = 1;
/// The same, unreadable: one of its files is gone.
const UNREADABLE: u8 = 2;
/// Five copies set aside beside it.
const ASIDE: u8 = 3;
/// Empty, and after the last pass `wasp restore` of the backup into a new
/// folder on the same device, cut at every write.
const RESTORE: u8 = 4;
/// Empty, then the site run as wasp runs it and stopped while the stop's
/// own pass copies: the stop cuts it short and closes the database.
const STOP: u8 = 5;
/// The site made by an earlier build, then the upgrade step and the
/// first pass after it.
const UPGRADE: u8 = 6;
/// The same up to the upgrade step, then the site run as wasp runs it,
/// its first pass after the upgrade beside the start, and a stop while
/// that pass is still running.
const UPGRADE_STOP: u8 = 7;
/// The same up to the first pass after the upgrade, then the earlier
/// build back on the site for a round and a pass, and the upgrade again.
const UPGRADE_BACK: u8 = 8;

/// Whether the site starts on the earlier build and is upgraded.
fn upgrading() -> bool {
    matches!(from(), UPGRADE | UPGRADE_STOP | UPGRADE_BACK)
}

/// `--earlier EXE`: the earlier build, for `--from upgrade`.
static EARLIER: Mutex<Option<PathBuf>> = Mutex::new(None);

fn set_earlier(exe: &str) {
    *EARLIER.lock().unwrap_or_else(|p| p.into_inner()) = Some(PathBuf::from(exe));
}

/// `--back EXE`: with `--from upgrade-back`, the build put back on the site
/// (the earlier build when not given). A build of this case, on a later
/// wasp than the earlier build, also restores each copy from before an
/// upgrade with its mark while it is back.
static BACK: Mutex<Option<PathBuf>> = Mutex::new(None);

fn from() -> u8 {
    FROM.load(Ordering::Relaxed)
}

fn from_name() -> &'static str {
    match from() {
        OLD => "a backup from before marks",
        UNREADABLE => "an unreadable backup from before marks",
        ASIDE => "copies set aside",
        RESTORE => "an empty folder, then a restore",
        STOP => "an empty folder, then a pass the stop cuts short",
        UPGRADE => "a site the earlier build made, then the upgrade",
        UPGRADE_STOP => "a site the earlier build made, the upgrade, and a stop in the first pass",
        UPGRADE_BACK => "a site the earlier build made, the upgrade, back and forward again",
        _ => "an empty folder",
    }
}

/// The starts `--from` takes.
const FROMS: &str = "old|unreadable|aside|restore|stop|upgrade|upgrade-stop|upgrade-back";

fn set_from(name: &str) -> Result<(), String> {
    FROM.store(
        match name {
            "old" => OLD,
            "unreadable" => UNREADABLE,
            "aside" => ASIDE,
            "restore" => RESTORE,
            "stop" => STOP,
            "upgrade" => UPGRADE,
            "upgrade-stop" => UPGRADE_STOP,
            "upgrade-back" => UPGRADE_BACK,
            other => {
                return Err(format!("--from {FROMS}, not {other}"));
            }
        },
        Ordering::Relaxed,
    );
    Ok(())
}

// ----- dry and kernel ----------------------------------------------------------

/// `--strict-restore`: a restore that fails leaves nothing in the new
/// folder, on every path (once wasp's restore cleans up after itself).
static STRICT_RESTORE: AtomicBool = AtomicBool::new(false);
/// `--read-only-restore`: a restore leaves the backup folder byte for byte
/// as it was, nex-db's `LOCK` and `synced` files too (once nex-db reads a
/// backup without writing in it). Until then such a change is counted.
static READ_ONLY_RESTORE: AtomicBool = AtomicBool::new(false);

/// Passes that set the backup aside and began a new base: in the workload,
/// in the start leg, and the bytes of each new base.
#[allow(clippy::type_complexity)]
static NEW_BASES: Mutex<(usize, usize, Vec<u64>)> = Mutex::new((0, 0, Vec::new()));

/// `dry --plant`: what is done to the backup folder before the first check.
static PLANT: Mutex<Option<String>> = Mutex::new(None);

/// The workload and the check once, with no power cut.
fn dry(args: &[String]) -> Result<(), String> {
    let mut sealed = false;
    let mut twice = false;
    let mut dir = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--sealed" => sealed = true,
            "--twice" => twice = true,
            "--keep-going" => KEEP_GOING.store(true, Ordering::Relaxed),
            "--from" => set_from(value()?)?,
            "--earlier" => set_earlier(value()?),
            "--back" => {
                *BACK.lock().unwrap_or_else(|p| p.into_inner()) = Some(PathBuf::from(value()?))
            }
            "--strict-restore" => STRICT_RESTORE.store(true, Ordering::Relaxed),
            "--read-only-restore" => READ_ONLY_RESTORE.store(true, Ordering::Relaxed),
            "--big-old" => BIG_OLD.store(true, Ordering::Relaxed),
            "--stop-after" => {
                STOP_AFTER.store(value()?.parse().map_err(text)?, Ordering::Relaxed);
            }
            "--plant" => {
                let what = value()?.clone();
                if ![
                    "half-good",
                    "missing-file",
                    "blob-tmp",
                    "old-window",
                    "mark-lost",
                    "aside-cut",
                    "aside-unreadable",
                    "aside-no-good",
                    "aside-missing-file",
                    "aside-older",
                    "restore-left",
                    "restore-torn-audit",
                    "restore-no-key",
                    "restore-half-db",
                    "reading-left",
                    "running-left",
                    "no-room",
                    "log-gone",
                    "upgrade-marked",
                ]
                .contains(&what.as_str())
                {
                    return Err(format!(
                        "--plant half-good|missing-file|blob-tmp|old-window|mark-lost|aside-cut|\
                         aside-no-good|aside-missing-file|aside-older|restore-left|\
                         restore-torn-audit|restore-no-key|restore-half-db|reading-left|running-left|no-room|\
                         log-gone|upgrade-marked, not {what}"
                    ));
                }
                *PLANT.lock().unwrap_or_else(|p| p.into_inner()) = Some(what);
            }
            other if !other.starts_with("--") => dir = Some(PathBuf::from(other)),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    let (dir, ours) = match dir {
        Some(dir) => (dir, false),
        None => (
            env::temp_dir().join(format!("outage-wasp-backups-{}", std::process::id())),
            true,
        ),
    };
    let result = outage::dry_run(
        &dir,
        |dir: &Path, acks: &mut Acks<Ack>| run_workload(dir, acks, sealed),
        |dir: &Path, acked: &[Ack]| {
            let plant = PLANT.lock().unwrap_or_else(|p| p.into_inner()).clone();
            if let Some(what) = plant {
                plant_in(dir, acked, sealed, &what)?;
            }
            keep_going(check(dir, acked, sealed))?;
            if twice {
                keep_going(check(dir, acked, sealed))?;
            }
            Ok::<(), String>(())
        },
    );
    if ours {
        let _ = std::fs::remove_dir_all(&dir);
    }
    let pushed = result.map_err(text)?;
    if let Some((what, report)) = kept_going() {
        print_counts();
        return Err(format!("no power cut, {what}\n{report}"));
    }
    println!(
        "no power cut ({}, from {}): the workload pushed {pushed} acknowledgements and \
         attempts, and the check accepts what it left",
        if sealed { "sealed" } else { "plain" },
        from_name()
    );
    print_counts();
    Ok(())
}

/// What `kernel` was asked for.
struct Options {
    fs: FileSystem,
    work: PathBuf,
    mount: PathBuf,
    sealed: bool,
    subsets: usize,
    block: u64,
    second: usize,
    failures: Option<String>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let (mut fs, mut work, mut mount, mut failures) = (None, None, None, None);
        let (mut subsets, mut block, mut second, mut sealed) = (32usize, 4096u64, 2000usize, false);
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or(format!("{arg} needs a value"));
            match arg.as_str() {
                "--fs" => fs = Some(value()?.clone()),
                "--work" => work = Some(value()?.clone()),
                "--mount" => mount = Some(value()?.clone()),
                "--sealed" => sealed = true,
                "--from" => set_from(value()?)?,
                "--earlier" => set_earlier(value()?),
                "--back" => {
                    *BACK.lock().unwrap_or_else(|p| p.into_inner()) = Some(PathBuf::from(value()?))
                }
                "--strict-restore" => STRICT_RESTORE.store(true, Ordering::Relaxed),
                "--read-only-restore" => READ_ONLY_RESTORE.store(true, Ordering::Relaxed),
                "--subsets" => subsets = value()?.parse().map_err(text)?,
                "--block" => block = value()?.parse().map_err(text)?,
                "--second" => second = value()?.parse().map_err(text)?,
                "--failures" => failures = Some(value()?.clone()),
                "--keep-going" => KEEP_GOING.store(true, Ordering::Relaxed),
                other => return Err(format!("unknown argument {other}\n{USAGE}")),
            }
        }
        Ok(Self {
            fs: match fs.as_deref() {
                Some("ext4") => FileSystem::Ext4,
                Some("xfs") => FileSystem::Xfs,
                other => return Err(format!("--fs ext4|xfs, not {other:?}")),
            },
            work: work.ok_or("--work DIR is missing")?.into(),
            mount: mount.ok_or("--mount DIR is missing")?.into(),
            sealed,
            subsets,
            block,
            second,
            failures,
        })
    }

    /// A failing state's report goes to the `--failures` file when there is
    /// one, and only the fact is returned.
    fn failed(&self, what: &str, report: &str) -> String {
        match &self.failures {
            Some(path) => match append(path, &format!("{what}\n{report}\n")) {
                Ok(()) => format!("a crash state fails the check; its report is in {path}"),
                Err(e) => format!("a crash state fails the check; {path}: {e}"),
            },
            None => format!("{what}\n{report}"),
        }
    }
}

fn append(path: &str, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(text.as_bytes())
}

/// `log FILE`: every entry of a `dm-log-writes` log, one a line: its
/// number, what it is (write, cached write, FUA write, flush, discard,
/// mark), its byte offset and length on the device, and a mark's label.
fn block_log(args: &[String]) -> Result<(), String> {
    use std::io::Write as _;
    let path = args.first().ok_or("log FILE")?;
    let log = outage::kernel::Log::open(path).map_err(text)?;
    let mut out = std::io::BufWriter::new(std::io::stdout().lock());
    for (n, e) in log.entries().iter().enumerate() {
        let what = if let Some(mark) = e.mark() {
            format!("mark {mark}")
        } else if e.is_discard() {
            format!("discard {} +{}", e.offset(), e.len())
        } else if !e.is_empty() {
            let kind = if e.is_fua() { "fua write" } else { "write" };
            let flush = if e.is_flush() { " with flush" } else { "" };
            format!("{kind}{flush} {} +{}", e.offset(), e.len())
        } else if e.is_flush() {
            "flush".to_owned()
        } else {
            "empty".to_owned()
        };
        writeln!(out, "{n:>8} {what}").map_err(text)?;
    }
    out.flush().map_err(text)
}

/// The workload on a logged device, the check on every crash state.
fn kernel(options: &Options) -> Result<(), String> {
    let kernel = Kernel::new(&options.work, &options.mount)
        .file_system(options.fs)
        .subsets(options.subsets)
        .block(options.block);
    let outage = Outage::new().kernel(kernel);
    let outage = match options.second {
        0 => outage.without_recovery_crashes(),
        states => outage.recovery(Budget::new(8, states)),
    };
    let sealed = options.sealed;
    let result = outage.run(
        |dir: &Path, acks: &mut Acks<Ack>| run_workload(dir, acks, sealed),
        |dir: &Path, acked: &[Ack]| keep_going(check(dir, acked, sealed)),
    );
    let report = match result {
        Ok(report) => report,
        Err(outage::Error::Failed(failure)) => {
            return Err(options.failed("power cut", &failure.to_string()));
        }
        Err(other) => return Err(text(other)),
    };
    println!(
        "{} ({}, from {})",
        report,
        if sealed { "sealed" } else { "plain" },
        from_name()
    );
    println!(
        "{} crash states checked, {} more after a second crash during recovery \
         ({} crash points in recovery), exhaustive at each crash point: {}, in recovery: {}",
        report.states_checked,
        report.recovery_states_checked,
        report.recovery_crash_points,
        report.exhaustive,
        report.recovery_exhaustive
    );
    println!(
        "crash points covered: {} of {} walked ({} recorded operations), {} skipped by the \
         budget; states checked: {} after a first crash, {} after a second",
        report.crash_points - report.crash_points_skipped,
        report.crash_points,
        report.operations,
        report.crash_points_skipped,
        report.states_checked,
        report.recovery_states_checked
    );
    print_counts();
    match kept_going() {
        Some((what, report)) => Err(options.failed(&format!("power cut, {what}"), &report)),
        None => Ok(()),
    }
}

/// `--keep-going`: a check that fails is noted and taken as passed, so the
/// run goes on; without it, the failure as it is.
fn keep_going(result: Result<(), String>) -> Result<(), String> {
    match result {
        Err(why) if KEEP_GOING.load(Ordering::Relaxed) => {
            note_failure(&why);
            Ok(())
        }
        other => other,
    }
}

/// At the end of a run with `--keep-going`: when any check failed, what to
/// say and the report, each kind of failure with where its cuts fell. The
/// run must then fail.
fn kept_going() -> Option<(String, String)> {
    let failed = std::mem::take(&mut *FAILED.lock().unwrap_or_else(|p| p.into_inner()));
    if failed.is_empty() {
        return None;
    }
    let checks: usize = failed.values().map(|f| f.0).sum();
    let mut report = String::new();
    for ((place, rule), (n, first, said)) in &failed {
        report.push_str(&format!(
            "{n} checks, the first the {first}th of the run: {place}\n  rule: {rule}\n  said: {said}\n"
        ));
    }
    Some((
        format!(
            "--keep-going: {checks} checks failed, {} kinds by place and rule",
            failed.len()
        ),
        report,
    ))
}

/// `--keep-going`: the failures seen, by where the cut fell and the rule
/// (the check's words with numbers taken out): how many checks, the run's
/// count at the first, and the first one's words.
#[allow(clippy::type_complexity)]
static FAILED: Mutex<BTreeMap<(String, String), (usize, usize, String)>> =
    Mutex::new(BTreeMap::new());
static KEEP_GOING: AtomicBool = AtomicBool::new(false);
/// Checks run so far, and where the last one's cut fell.
static CHECKS: AtomicUsize = AtomicUsize::new(0);
static PLACE: Mutex<String> = Mutex::new(String::new());
/// `--from upgrade`: checks by where the cut fell, after a first cut and
/// after a second.
static PLACES: Mutex<BTreeMap<String, (usize, usize)>> = Mutex::new(BTreeMap::new());

/// Where the cut the check is on fell, finer than its phase; counted when
/// `count`, once per check.
fn set_place(place: String, count: bool) {
    if !count {
        *PLACE.lock().unwrap_or_else(|p| p.into_inner()) = place;
        return;
    }
    let second = SECOND.load(Ordering::Relaxed);
    let mut places = PLACES.lock().unwrap_or_else(|p| p.into_inner());
    let entry = places.entry(place.clone()).or_default();
    if second {
        entry.1 += 1;
    } else {
        entry.0 += 1;
    }
    *PLACE.lock().unwrap_or_else(|p| p.into_inner()) = place;
}

fn note_failure(why: &str) {
    let place = format!(
        "{}{}",
        PLACE.lock().unwrap_or_else(|p| p.into_inner()),
        if SECOND.load(Ordering::Relaxed) {
            ", after a second cut"
        } else {
            ""
        }
    );
    let mut rule = String::new();
    for c in why.chars().take(400) {
        if c.is_ascii_digit() {
            if !rule.ends_with('#') {
                rule.push('#');
            }
        } else {
            rule.push(c);
        }
    }
    let at = CHECKS.load(Ordering::Relaxed);
    FAILED
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry((place, rule))
        .or_insert_with(|| (0, at, why.to_owned()))
        .0 += 1;
}

fn print_counts() {
    println!(
        "first-crash states, told apart by what their files hold: {}",
        FIRSTS.lock().unwrap_or_else(|p| p.into_inner()).len()
    );
    println!(
        "by where the first crash fell: first-crash states told apart, first-crash checks run \
         (the same state may be checked more than once), checks after a second crash:"
    );
    for (phase, (firsts, tried, seconds)) in PHASES.lock().unwrap_or_else(|p| p.into_inner()).iter()
    {
        println!("  {:>7} {:>7} {:>7}  {phase}", firsts.len(), tried, seconds);
    }
    let bases = NEW_BASES.lock().unwrap_or_else(|p| p.into_inner()).clone();
    println!(
        "passes that set the backup aside and began a new base: {} in the workload, {} after \
         a crash; bytes in each new base: {}",
        bases.0,
        bases.1,
        match (bases.2.iter().min(), bases.2.iter().max()) {
            (Some(lo), Some(hi)) => format!("{lo} to {hi}, {} in all", bases.2.iter().sum::<u64>()),
            _ => "none".to_owned(),
        }
    );
    println!(
        "bytes restores and their checks cut off the end of the backup's log: {}",
        WAL_CUT_BYTES.load(Ordering::Relaxed)
    );
    let places = PLACES.lock().unwrap_or_else(|p| p.into_inner());
    if !places.is_empty() {
        println!("by where the cut fell: checks after a first cut, after a second:");
        for (place, (first, second)) in places.iter() {
            println!("  {first:>7} {second:>7}  {place}");
        }
    }
    drop(places);
    println!("what the restore leg found, in checks:");
    for (what, n) in OUTCOMES.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        println!("  {n:>7}  {what}");
    }
}

// ----- a restore beside a running pass ------------------------------------------

/// Originals made in each round of `race`, a few kilobytes to a few tens.
const RACE_FILES: usize = 300;
/// Posts saved in each round of `race`, each with a body this long: some
/// megabytes of log between passes.
const RACE_POSTS: usize = 120;
const RACE_BODY: usize = 24_000;

/// `race`: restores and checks of the backup folder while a pass runs into
/// it, as `wasp restore --verify` run by hand beside a running site. Each
/// round makes an account, a few hundred originals and some megabytes of
/// posts, then runs one pass while three other threads restore the folder
/// and check it with `--verify` over and over, starting at different
/// points of the pass (spread by how long the last pass took).
///
/// - The pass finishes whole, and a restore after it goes to its commit
///   and holds everything the site holds, every original's file whole.
/// - A restore during the pass that works goes to a finished pass, the
///   last one or this one, and holds what that one held.
///
/// Each restore is counted by the part of the pass it began in, as the
/// folder showed it: no running mark; marked running with none of the new
/// files copied yet (the database's backup and the audit files); while
/// the new files are copied; with all of them copied (their check and the
/// finish).
///
/// With nex-db 0.9.55 a restore takes no lock on the backup, and one that
/// reads the log while the pass appends to it can fail or come back short
/// at the log's end. Those are counted apart; with `--strict-race` they
/// fail.
fn race(args: &[String]) -> Result<(), String> {
    let (mut sealed, mut rounds, mut strict, mut dir) = (false, 6usize, false, None);
    let (mut no_readers, mut trace) = (false, false);
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--sealed" => sealed = true,
            "--strict-race" => strict = true,
            "--no-readers" => no_readers = true,
            "--trace" => trace = true,
            "--rounds" => {
                rounds = args
                    .next()
                    .and_then(|n| n.parse().ok())
                    .ok_or("--rounds N")?;
            }
            other if !other.starts_with("--") => dir = Some(PathBuf::from(other)),
            other => return Err(format!("unknown argument {other}\n{USAGE}")),
        }
    }
    if rounds == 0 || rounds > 40 {
        return Err("--rounds 1 to 40".to_owned());
    }
    let (dir, ours) = match dir {
        Some(dir) => (dir, false),
        None => (
            env::temp_dir().join(format!("outage-wasp-race-{}", std::process::id())),
            true,
        ),
    };
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(text)?;
    let mut counts: BTreeMap<String, usize> = BTreeMap::new();
    let result = race_in(&dir, sealed, rounds, strict, no_readers, trace, &mut counts);
    if ours {
        let _ = std::fs::remove_dir_all(&dir);
    }
    let said = format!(
        "race ({}): {rounds} rounds of {RACE_FILES} originals and {RACE_POSTS} posts of \
         {RACE_BODY} bytes, a pass after each with restores and checks beside it",
        if sealed { "sealed" } else { "plain" }
    );
    match &result {
        Ok(()) => println!("{said}; the passes and the restores after them are whole"),
        Err(e) => println!("{said}; it failed: {e}"),
    }
    for (what, n) in &counts {
        println!("  {n:>7}  {what}");
    }
    result
}

/// What a site holds, as the race checks it: the database's position, the
/// accounts, the posts and the originals, and the originals whose file is
/// not whole (every one, or with `sample` every tenth).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Tally {
    at: u64,
    accounts: usize,
    posts: usize,
    originals: usize,
}

fn tally(site: &Site, sample: bool) -> Result<Tally, String> {
    let accounts = NexAuth::new(site.db.clone())
        .account_rows()
        .map_err(text)?
        .len();
    let posts = NexStore::new(site.db.clone())
        .load()
        .map_err(|e| format!("the content does not load: {e:?}"))?
        .len();
    let records = site.originals.records()?;
    let files: Arc<dyn Objects> = site.files.clone();
    for (i, r) in records.iter().enumerate() {
        if sample && i % 10 != 0 {
            continue;
        }
        site.originals
            .verify_copy(files.clone(), r)
            .map_err(|e| format!("original {} is not whole: {e}", r.key))?;
    }
    Ok(Tally {
        at: site.db.position(),
        accounts,
        posts,
        originals: records.len(),
    })
}

/// Original `i` of round `r` in `race`: its own bytes, 4 to 36 kilobytes.
fn race_image(r: usize, i: usize) -> Vec<u8> {
    let size = 4_000 + (i * 7919 + r * 104_729) % 32_000;
    let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0];
    v.extend((0..size).map(|j| ((j * (i + 5) + r * 31 + i * 13) % 251) as u8));
    v.extend_from_slice(format!("race {r} {i}").as_bytes());
    v
}

/// One round of `race`: an account, the originals, the posts.
fn race_round(site: &Site, r: usize) -> Result<(), String> {
    match NexAuth::new(site.db.clone())
        .add_account(
            &format!("race{r}@example.com"),
            "Race",
            "member",
            Some(PASSWORD),
        )
        .map_err(text)?
    {
        Added::Made(_) => {}
        other => return Err(format!("race account {r}: {other:?}")),
    }
    for i in 0..RACE_FILES {
        site.originals
            .put(&mut race_image(r, i).as_slice(), Some(7))
            .map_err(|e| format!("race original {r}.{i}: {e}"))?;
    }
    let store = Arc::new(NexStore::new(site.db.clone()));
    let content = Content::new(Manifest::open(store, "", false).map_err(|e| format!("{e:?}"))?);
    for i in 0..RACE_POSTS {
        let (slug, title) = (format!("race-{r}-{i}"), format!("Race {r} {i}"));
        let body: String = format!("Round {r}, post {i}. ")
            .repeat(RACE_BODY / 20)
            .chars()
            .take(RACE_BODY)
            .collect();
        let draft = Draft {
            kind: Kind::Post,
            slug: &slug,
            title: &title,
            summary: "",
            body: &body,
            date: DATE,
            meta: Meta::default(),
            fields: Vec::new(),
            publish: Publish::default(),
        };
        content
            .save(&draft, None)
            .map_err(|e| format!("race post {r}.{i}: {e:?}"))?;
    }
    Ok(())
}

/// The files in the backup's copy of the originals, `tmp/` left out.
fn copied_files(to: &Path) -> usize {
    files_under(&to.join("blobs").join("users.originals"))
        .iter()
        .filter(|f| {
            !f.to_string_lossy()
                .replace('\\', "/")
                .contains("/users.originals/tmp/")
        })
        .count()
}

fn race_in(
    dir: &Path,
    sealed: bool,
    rounds: usize,
    strict: bool,
    no_readers: bool,
    trace: bool,
    counts: &mut BTreeMap<String, usize>,
) -> Result<(), String> {
    let t0 = std::time::Instant::now();
    let say = |what: String| {
        if trace {
            eprintln!("[{:>9.3} ms] {what}", t0.elapsed().as_secs_f64() * 1000.0);
        }
    };
    if sealed {
        new_secret(&dir.join("gate.key"))?;
    }
    let secret = sealed.then(|| dir.join("gate.key"));
    let site = Site::open(dir, sealed)?;
    let to = dir.join("backup");
    let mut last: Option<Tally> = None;
    let mut took = Duration::from_millis(300);
    let outcome_of = (|| {
        for r in 0..rounds {
            race_round(&site, r)?;
            let now = tally(&site, true)?;
            let files_before = copied_files(&to);
            let files_after = files_before + RACE_FILES;
            let running = AtomicBool::new(true);
            let began = std::time::Instant::now();
            type Seen = Vec<(String, Result<Tally, String>)>;
            let (pass, seen, skipped) = std::thread::scope(|scope| {
                // Reader 0 restores while the database's backup is written
                // (marked running, no new file copied yet); readers 1 and 3
                // restore and reader 2 checks with --verify while the new
                // files are copied. Each waits for its part, so its tries
                // land there, the first pass's too: a pass takes the
                // folder's lock before it writes its running mark, so a
                // reader begun before it would only have the pass skipped.
                let readers: Vec<_> = (0..if no_readers { 0 } else { 4u32 })
                    .map(|n| {
                        let (running, to, secret) = (&running, &to, &secret);
                        scope.spawn(move || {
                            std::thread::sleep(Duration::from_millis(u64::from(n) * 2));
                            let mut seen: Seen = Vec::new();
                            while running.load(Ordering::Relaxed) {
                                let part = if !to.join(wasp::backup::RUNNING).exists() {
                                    "no running mark"
                                } else {
                                    let copied = copied_files(to);
                                    if copied <= files_before {
                                        "marked running, no new file copied yet"
                                    } else if copied < files_after {
                                        "while the new files are copied"
                                    } else {
                                        "all new files copied, before the finish"
                                    }
                                };
                                let mine = match n {
                                    0 => "marked running, no new file copied yet",
                                    _ => "while the new files are copied",
                                };
                                if part != mine {
                                    std::thread::sleep(Duration::from_millis(1));
                                    continue;
                                }
                                say(format!("round {r} reader {n} begins, {part}"));
                                let got = if n == 2 {
                                    wasp::backup::verify(to, secret.as_deref())
                                        .map(|_| None)
                                        .map_err(|v| format!("--verify: {v}"))
                                } else {
                                    let scratch = scratch_dir();
                                    let got = restore_whole(to, &scratch, secret.as_deref())
                                        .map_err(|e| format!("restore: {e}"))
                                        .and_then(|_| {
                                            let restored = Site::open(&scratch, sealed)?;
                                            let t = tally(&restored, true);
                                            restored.close()?;
                                            t.map(Some)
                                        });
                                    let _ = std::fs::remove_dir_all(&scratch);
                                    got
                                };
                                say(format!(
                                    "round {r} reader {n} ends: {}",
                                    match &got {
                                        Ok(_) => "ok".to_owned(),
                                        Err(e) => e.chars().take(120).collect(),
                                    }
                                ));
                                match got {
                                    Ok(None) => seen.push((part.to_owned(), Err(String::new()))),
                                    Ok(Some(t)) => seen.push((part.to_owned(), Ok(t))),
                                    Err(e) => seen.push((part.to_owned(), Err(e))),
                                }
                            }
                            seen
                        })
                    })
                    .collect();
                say(format!("round {r} pass begins"));
                let mut pass = site.pass(dir);
                // A pass that finds a restore or check reading the folder
                // is skipped; the next one tries again.
                let mut skipped = 0;
                while pass.skipped && skipped < 2 {
                    skipped += 1;
                    std::thread::sleep(Duration::from_millis(200));
                    pass = site.pass(dir);
                }
                say(format!(
                    "round {r} pass ends: finished {}, after {skipped} skipped",
                    pass.finished
                ));
                running.store(false, Ordering::Relaxed);
                let seen: Seen = readers
                    .into_iter()
                    .flat_map(|r| r.join().unwrap_or_default())
                    .collect();
                (pass, seen, skipped)
            });
            took = began.elapsed();
            if skipped > 0 {
                *counts
                    .entry("passes skipped while a restore or check read the folder".to_owned())
                    .or_default() += skipped;
            }
            *counts
                .entry(format!("pass {r} took {} ms", took.as_millis()))
                .or_default() += 1;
            for (part, got) in seen {
                let key = match got {
                    Err(e) if e.is_empty() => format!("--verify clean, begun {part}"),
                    Ok(t) if t == now || last.as_ref() == Some(&t) => {
                        format!("restores whole, at a finished pass, begun {part}")
                    }
                    Ok(t) => {
                        let what = format!(
                            "a restore begun {part} came back at commit {} with {} originals; \
                             the finished passes are {:?} and {:?}",
                            t.at,
                            t.originals,
                            last.as_ref().map(|l| (l.at, l.originals)),
                            (now.at, now.originals)
                        );
                        if strict {
                            return Err(what);
                        }
                        format!(
                            "restores that came back short (nex-db, the log's end), begun {part}"
                        )
                    }
                    Err(e) => {
                        let e = e.replace(&*to.to_string_lossy(), "<backup>");
                        if e.contains("wasp-verify-") {
                            // Two opens of a backup in one process in the
                            // same clock tick take the same temporary
                            // folder name; `wasp restore --verify` runs one
                            // per process.
                            format!(
                                "--verify refused, its temporary folder's name taken by another \
                                 open in this process, begun {part}"
                            )
                        } else if e.contains("a backup pass is writing")
                            && e.contains("still after")
                        {
                            format!(
                                "refused, a pass writing the folder for over 30 s, begun {part}"
                            )
                        } else if last.is_none()
                            && (e.contains("holds no backup") || e.contains("ran to its end"))
                        {
                            format!("refused before the first pass finished, begun {part}")
                        } else {
                            if strict {
                                return Err(format!("a restore begun {part} failed: {e}"));
                            }
                            format!(
                                "failed (nex-db, the log's end), begun {part}: {}",
                                e.chars().take(100).collect::<String>()
                            )
                        }
                    }
                };
                *counts.entry(key).or_default() += 1;
            }
            if !pass.finished {
                return Err(format!(
                    "pass {r}, with restores beside it, did not finish: {:?}; files: {:?}",
                    pass.made, pass.blobs
                ));
            }
            wasp::backup::verify(&to, secret.as_deref())
                .map_err(|e| format!("after pass {r}, --verify refuses the folder: {e}"))?;
            let scratch = scratch_dir();
            let after = (|| {
                restore_whole(&to, &scratch, secret.as_deref())
                    .map_err(|e| format!("after pass {r}, the folder does not restore: {e}"))?;
                let restored = Site::open(&scratch, sealed)?;
                let t = tally(&restored, false);
                restored.close()?;
                let t = t.map_err(|e| format!("after pass {r}, the restore: {e}"))?;
                if t != now {
                    return Err(format!(
                        "after pass {r}, the restore holds {t:?}, and the pass was at {now:?}"
                    ));
                }
                Ok(())
            })();
            let _ = std::fs::remove_dir_all(&scratch);
            after?;
            last = Some(now);
        }
        Ok(())
    })();
    let closed = site.close();
    outcome_of?;
    closed
}

// ----- the workload ------------------------------------------------------------

/// What the workload tells the check. An attempt is pushed before a change
/// a power cut may leave done or not done; the acknowledgement after it
/// says the call returned.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ack {
    /// The site is open: database, originals store, audit file.
    Ready,
    /// Item `k` is about to be made: an account, a post or an original
    /// ([`item_kind`]).
    ItemTry(usize),
    /// Item `k` is made.
    Item(usize),
    /// Pass `n` is about to start, with `items` made and the database at
    /// `position`.
    PassTry { n: u32, items: usize, position: u64 },
    /// Pass `n` returned, finished whole or not.
    Pass { n: u32, finished: bool },
    /// With `--from old|unreadable`, after pass 0: the workload is about to
    /// take pass 0's mark away; with `--from unreadable` the base file it
    /// will take out next, as a path inside `nex`.
    MarkTry { victim: Option<String> },
    /// With `--from unreadable`: the mark is gone, and the workload is
    /// about to take that base file out.
    BaseTry,
    /// The backup from before marks is in the folder: pass 0's, its marks
    /// taken away (and with `--from unreadable` a file of it gone). What
    /// its files hold, as one number.
    Old { print: u64 },
    /// The copies set aside are in the folder: `nex.<at>.old`, and what
    /// each holds.
    Asides(Vec<(u64, u64)>),
    /// The site is closed.
    Closed,
    /// With `--from restore`, after the close: `wasp restore` of the backup
    /// into a new folder beside it is about to start.
    RestoreTry,
    /// That restore returned, whole.
    Restored,
    /// With `--from upgrade`: the earlier build is about to make the site.
    EarlierTry,
    /// It made it and closed it cleanly. What each file of the backup it
    /// made holds, its marks left out.
    Earlier { prints: BTreeMap<String, u64> },
    /// `wasp db upgrade --reauthenticate` is about to run.
    UpgradeTry,
    /// It accepted the database.
    Upgraded,
    /// With `--from upgrade-back`, the site closed after the first pass
    /// after the upgrade: the earlier build is about to run on it again,
    /// making items from `from` on and a pass.
    BackTry { from: usize },
    /// The earlier build made them, its pass returned, and it closed.
    Back,
    /// `wasp db upgrade --reauthenticate` again, after going back.
    UpgradeAgainTry,
    /// It accepted the database again.
    UpgradedAgain,
}

/// Items made before each pass: an account, a post and an original each
/// time.
const PER_ROUND: usize = 3;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum ItemKind {
    Account,
    Post,
    Original,
}

fn item_kind(k: usize) -> ItemKind {
    match k % PER_ROUND {
        0 => ItemKind::Account,
        1 => ItemKind::Post,
        _ => ItemKind::Original,
    }
}

fn email(k: usize) -> String {
    format!("user{k}@example.com")
}

fn slug(k: usize) -> String {
    format!("post-{k}")
}

const PASSWORD: &str = "a long password for the case 7";
const DATE: &str = "2026-12-25";

/// Original `k`'s bytes: a JPEG's first bytes, then a pattern of its own,
/// from one block to many.
fn image(k: usize) -> Vec<u8> {
    let size = [3_000usize, 70_000, 200_000][k / PER_ROUND % 3];
    let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0];
    v.extend((0..size).map(|j| ((j * (k + 3) + k * 17) % 251) as u8));
    v
}

fn key(k: usize) -> OriginalKey {
    OriginalKey::of(&image(k))
}

/// `dry --stop-after N`: the workload stops once it has pushed `N`, and the
/// check runs on what that left.
static STOP_AFTER: AtomicUsize = AtomicUsize::new(usize::MAX);
static PUSHED: AtomicUsize = AtomicUsize::new(0);
const STOPPED: &str = "stopped by --stop-after";

fn push(acks: &mut Acks<Ack>, ack: Ack) -> Result<(), String> {
    stop::log_ack(&ack);
    acks.push(ack);
    if PUSHED.fetch_add(1, Ordering::Relaxed) + 1 >= STOP_AFTER.load(Ordering::Relaxed) {
        return Err(STOPPED.to_owned());
    }
    Ok(())
}

fn run_workload(dir: &Path, acks: &mut Acks<Ack>, sealed: bool) -> Result<(), String> {
    match workload(dir, acks, sealed) {
        Err(e) if e == STOPPED => Ok(()),
        other => other,
    }
}

/// One site as wasp opens it at boot: the database, the realm's originals
/// (their files sealed when there is a master secret) and the audit file
/// beside the database.
struct Site {
    db: NexDb,
    files: Arc<LocalFiles>,
    originals: Originals,
}

impl Site {
    fn open(dir: &Path, sealed: bool) -> Result<Site, String> {
        let (db_key, keys) = if sealed {
            let master = wasp::secret::read(&dir.join("gate.key"))?;
            let db_key = wasp::secret::derive(&master, wasp::secret::DATABASE_KEY)?;
            (
                Some(db_key),
                Some(Arc::new(BlobKeys::from_master(&master)?)),
            )
        } else {
            (None, None)
        };
        let db = NexDb::open_keyed(&dir.join("nex"), Duration::ZERO, db_key.as_deref())
            .map_err(|e| format!("the database does not open: {e}"))?;
        let root = dir.join("blobs").join("users.originals");
        let files = Arc::new(LocalFiles::open(&root).map_err(text)?);
        if keys.is_some()
            && !files.sealed().map_err(text)?
            && files.list().map_err(text)?.is_empty()
        {
            files.set_sealed(true).map_err(text)?;
        }
        let records: Arc<dyn OriginalRecords> = Arc::new(NexAuth::new(db.clone()));
        let originals = Originals::new(files.clone(), keys, records, "users")
            .map_err(text)?
            .with_disk(DiskGuard::new(&root));
        Ok(Site {
            db,
            files,
            originals,
        })
    }

    fn close(self) -> Result<(), String> {
        let Site {
            db,
            files,
            originals,
        } = self;
        drop((files, originals));
        db.close(Duration::from_secs(30))
            .map_err(|held| format!("the database did not close: {held} handle(s) held"))
    }

    /// Makes item `k`.
    fn make(&self, dir: &Path, k: usize) -> Result<(), String> {
        match item_kind(k) {
            ItemKind::Account => {
                match NexAuth::new(self.db.clone())
                    .add_account(&email(k), &format!("User {k}"), "member", Some(PASSWORD))
                    .map_err(text)?
                {
                    Added::Made(_) => {}
                    other => return Err(format!("account {k}: {other:?}")),
                }
            }
            ItemKind::Post => {
                let store = Arc::new(NexStore::new(self.db.clone()));
                let content =
                    Content::new(Manifest::open(store, "", false).map_err(|e| format!("{e:?}"))?);
                let (slug, title, body) = (slug(k), format!("Post {k}"), body(k));
                let draft = Draft {
                    kind: Kind::Post,
                    slug: &slug,
                    title: &title,
                    summary: "",
                    body: &body,
                    date: DATE,
                    meta: Meta::default(),
                    fields: Vec::new(),
                    publish: Publish::default(),
                };
                content
                    .save(&draft, None)
                    .map_err(|e| format!("post {k}: {e:?}"))?;
            }
            ItemKind::Original => {
                let added = self
                    .originals
                    .put(&mut image(k).as_slice(), Some(7))
                    .map_err(|e| format!("original {k}: {e}"))?;
                if !added.new || added.original.key != key(k) {
                    return Err(format!("original {k}: {added:?}"));
                }
            }
        }
        // A line in the audit file, as the site writes one for each change.
        wasp::audit::append(
            &dir.join(wasp::audit::FILE),
            &format!("item {k} made by the case\n"),
        )
    }

    /// The items the database holds, each checked whole: accounts by their
    /// email, posts by their slug and text, originals by their record and
    /// their file read back against its SHA-256.
    /// `OUTAGE_FILL_MB=N`: about N MB of posts no item makes, written once
    /// when the site is new, so the database is the size of a real one.
    /// The checks leave them out.
    fn fill(&self) -> Result<(), String> {
        let Some(mb) = fill_mb() else {
            return Ok(());
        };
        let store = Arc::new(NexStore::new(self.db.clone()));
        let content = Content::new(Manifest::open(store, "", false).map_err(|e| format!("{e:?}"))?);
        let mut x: u64 = 0x2545_F491_4F6C_DD1D;
        const ABC: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        for i in 0..(mb * 10).div_ceil(9) {
            let body: String = (0..900_000)
                .map(|_| {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    char::from(ABC[(x % 64) as usize])
                })
                .collect();
            let (slug, title) = (format!("fill-{i}"), format!("Fill {i}"));
            let draft = Draft {
                kind: Kind::Post,
                slug: &slug,
                title: &title,
                summary: "",
                body: &body,
                date: DATE,
                meta: Meta::default(),
                fields: Vec::new(),
                publish: Publish::default(),
            };
            content
                .save(&draft, None)
                .map_err(|e| format!("fill {i}: {e:?}"))?;
        }
        Ok(())
    }

    fn items(&self) -> Result<BTreeSet<usize>, String> {
        let mut found = BTreeSet::new();
        let auth = NexAuth::new(self.db.clone());
        for row in auth.account_rows().map_err(text)? {
            match row
                .identifier
                .strip_prefix("user")
                .and_then(|r| r.strip_suffix("@example.com"))
                .and_then(|n| n.parse::<usize>().ok())
            {
                Some(k) if item_kind(k) == ItemKind::Account => {
                    found.insert(k);
                }
                _ => return Err(format!("an account no item made: {}", row.identifier)),
            }
        }
        let stored = NexStore::new(self.db.clone())
            .load()
            .map_err(|e| format!("the content does not load: {e:?}"))?;
        for s in stored {
            if fill_mb().is_some() && s.slug.starts_with("fill-") {
                continue;
            }
            let Some(k) = s
                .slug
                .strip_prefix("post-")
                .and_then(|n| n.parse::<usize>().ok())
                .filter(|k| item_kind(*k) == ItemKind::Post)
            else {
                return Err(format!("a post no item made: {}", s.slug));
            };
            if s.title != format!("Post {k}") || s.body != body(k) {
                return Err(format!("post {k} is not whole"));
            }
            found.insert(k);
        }
        let files: Arc<dyn Objects> = self.files.clone();
        for r in self.originals.records()? {
            let Some(k) = (0..ROUNDS * PER_ROUND)
                .filter(|k| item_kind(*k) == ItemKind::Original)
                .find(|k| key(*k) == r.key)
            else {
                return Err(format!("an original no item made: {}", r.key));
            };
            self.originals
                .verify_copy(files.clone(), &r)
                .map_err(|e| format!("original {k} is not whole: {e}"))?;
            found.insert(k);
        }
        Ok(found)
    }

    /// One backup pass into `dir/backup`, the site's own.
    fn pass(&self, dir: &Path) -> wasp::backup::Pass {
        let stores: OriginalStores = Arc::new(Mutex::new(vec![(
            "users".to_owned(),
            self.originals.clone(),
        )]));
        let files: Arc<dyn Objects> = self.files.clone();
        let blobs: Blobs = vec![("users.originals".to_owned(), files)];
        let to = dir.join("backup");
        let pass = wasp::backup::back_up_once(&self.db, &to, Some(dir), &blobs, &stores);
        if let Ok(made) = &pass.made
            && !made.incremental
            && made.set_aside.is_some()
        {
            let bytes: u64 = files_under(&to.join("nex"))
                .iter()
                .filter_map(|f| std::fs::metadata(f).ok())
                .map(|m| m.len())
                .sum();
            let mut bases = NEW_BASES.lock().unwrap_or_else(|p| p.into_inner());
            if dir.join("outage-check-ran").exists() {
                bases.1 += 1;
            } else {
                bases.0 += 1;
            }
            bases.2.push(bytes);
        }
        pass
    }
}

/// `--big-old`: the first round's post is 900,000 characters of text that
/// doesn't compress, so the backup pass 0 makes is far larger than what one
/// pass after it adds (for `--plant no-room`).
static BIG_OLD: AtomicBool = AtomicBool::new(false);

fn body(k: usize) -> String {
    if k == 1 && BIG_OLD.load(Ordering::Relaxed) {
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        return (0..900_000)
            .map(|_| {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                char::from(b'a' + (x % 26) as u8)
            })
            .collect();
    }
    format!("The text of post {k}. ").repeat(40)
}

/// `OUTAGE_FILL_MB`, if set.
fn fill_mb() -> Option<usize> {
    env::var("OUTAGE_FILL_MB")
        .ok()?
        .parse()
        .ok()
        .filter(|n| *n > 0)
}

/// The rounds of items, the most any workload makes.
const ROUNDS: usize = 4;

/// One round: an account, a post and an original, and a line in the audit
/// file after each.
fn round(site: &Site, dir: &Path, acks: &mut Acks<Ack>, made: &mut usize) -> Result<(), String> {
    if *made == 0 {
        site.fill()?;
    }
    for _ in 0..PER_ROUND {
        let k = *made;
        push(acks, Ack::ItemTry(k))?;
        site.make(dir, k)?;
        push(acks, Ack::Item(k))?;
        *made += 1;
    }
    Ok(())
}

/// Pass `n`, which must finish whole, or with `expect_whole` false must
/// fail, having been unable to read the backup from before marks.
fn pass(
    site: &Site,
    dir: &Path,
    acks: &mut Acks<Ack>,
    n: u32,
    made: usize,
    expect_whole: bool,
) -> Result<(), String> {
    push(
        acks,
        Ack::PassTry {
            n,
            items: made,
            position: site.db.position(),
        },
    )?;
    let pass = site.pass(dir);
    if pass.finished != expect_whole {
        return Err(format!(
            "pass {n} finished: {}, and should have: {expect_whole}; {:?}; files: {:?}",
            pass.finished, pass.made, pass.blobs
        ));
    }
    if !expect_whole {
        match &pass.made {
            Err(e) if e.contains("could not be read") => {}
            other => return Err(format!("pass {n} failed another way: {other:?}")),
        }
    }
    push(
        acks,
        Ack::Pass {
            n,
            finished: pass.finished,
        },
    )
}

fn workload(dir: &Path, acks: &mut Acks<Ack>, sealed: bool) -> Result<(), String> {
    if upgrading() {
        #[cfg(not(feature = "earlier"))]
        return upgrade::workload(dir, acks, sealed);
        #[cfg(feature = "earlier")]
        return Err("--from upgrade is not for the earlier build".to_owned());
    }
    if sealed {
        new_secret(&dir.join("gate.key"))?;
    }
    let site = Site::open(dir, sealed)?;
    push(acks, Ack::Ready)?;
    let mut made = 0;
    round(&site, dir, acks, &mut made)?;
    let to = dir.join("backup");
    match from() {
        OLD | UNREADABLE => {
            pass(&site, dir, acks, 0, made, true)?;
            // As a release before marks left it: the same backup with no
            // marks (the same nex-db, which wrote all of it). Each removal
            // is said first, so the check knows what may be gone.
            let nex = to.join("nex");
            let victim = (from() == UNREADABLE)
                .then(|| victim_in(&nex))
                .transpose()?;
            push(
                acks,
                Ack::MarkTry {
                    victim: victim.clone(),
                },
            )?;
            remove_synced(&nex.join(wasp::backup::GOOD))?;
            if let Some(victim) = victim {
                push(acks, Ack::BaseTry)?;
                break_old(&nex, &victim)?;
            }
            push(
                acks,
                Ack::Old {
                    print: fingerprint(&to.join("nex")),
                },
            )?;
            round(&site, dir, acks, &mut made)?;
            // The unreadable one is damaged as nex-db sees it: the first
            // read puts it aside at once and begins a new base.
            pass(&site, dir, acks, 1, made, true)?;
            if from() == UNREADABLE
                && !to.read_dir().map_err(text)?.any(|e| {
                    e.is_ok_and(|e| e.file_name().to_string_lossy().ends_with(".unreadable"))
                })
            {
                return Err(
                    "pass 1 finished without putting the unreadable backup aside".to_owned(),
                );
            }
        }
        ASIDE => {
            pass(&site, dir, acks, 0, made, true)?;
            let asides = make_asides(&to)?;
            push(acks, Ack::Asides(asides))?;
            round(&site, dir, acks, &mut made)?;
            pass(&site, dir, acks, 1, made, true)?;
        }
        RESTORE => {
            pass(&site, dir, acks, 1, made, true)?;
            round(&site, dir, acks, &mut made)?;
            pass(&site, dir, acks, 2, made, true)?;
        }
        STOP => {
            pass(&site, dir, acks, 1, made, true)?;
            round(&site, dir, acks, &mut made)?;
            pass(&site, dir, acks, 2, made, true)?;
            return stop::run_and_stop(site, dir, acks, made);
        }
        _ => {
            pass(&site, dir, acks, 1, made, true)?;
            round(&site, dir, acks, &mut made)?;
            pass(&site, dir, acks, 2, made, true)?;
            round(&site, dir, acks, &mut made)?;
            pass(&site, dir, acks, 3, made, true)?;
        }
    }
    site.close()?;
    push(acks, Ack::Closed)?;
    if from() == RESTORE {
        // The backup as the restore finds it, for the check (in this same
        // process) to hold it to.
        *RESTORE_FROM.lock().unwrap_or_else(|p| p.into_inner()) = Some((
            all_prints(&to),
            wal_bytes(&to),
            wasp::backup::restore_point(&to).ok(),
            wal_times(&to),
        ));
        push(acks, Ack::RestoreTry)?;
        let secret = sealed.then(|| dir.join("gate.key"));
        restore_whole(&to, &dir.join(RESTORED), secret.as_deref())
            .map_err(|e| format!("the restore: {e}"))?;
        push(acks, Ack::Restored)?;
    }
    Ok(())
}

/// Takes one file out of the database backup `nex`, one a restore copies
/// as it is: nex-db then can't read it, and says so as a file it can't
/// read, not as damage.
/// The base file `--from unreadable` takes out of the backup: the largest,
/// as a path inside `nex`.
fn victim_in(nex: &Path) -> Result<String, String> {
    let victim = files_under(nex)
        .into_iter()
        .filter(|p| {
            let s = p.to_string_lossy().replace('\\', "/");
            s.contains("/base/") && !s.contains(".dump/")
        })
        .max_by_key(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0))
        .ok_or("the backup holds no base file to take out")?;
    let inside = victim.strip_prefix(nex).map_err(text)?;
    Ok(inside.to_string_lossy().replace('\\', "/"))
}

fn break_old(nex: &Path, victim: &str) -> Result<(), String> {
    remove_synced(&nex.join(victim))?;
    let probe = env::temp_dir().join(format!("outage-wasp-probe-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&probe);
    let read = nex_db::restore(nex, &probe, nex_db::RestorePoint::Latest);
    let _ = std::fs::remove_dir_all(&probe);
    match read {
        Ok(_) => Err("the backup still reads with a base file taken out".to_owned()),
        Err(
            e @ (nex_db::Error::Corrupt { .. }
            | nex_db::Error::LogDamaged { .. }
            | nex_db::Error::StoreDamaged { .. }
            | nex_db::Error::NewerFormat { .. }),
        ) => Err(format!(
            "the backup with a base file taken out reads as damaged: {e}"
        )),
        Err(_) => Ok(()),
    }
}

/// The times of the copies set aside: one whole (its pass finished), one
/// noted as finished but not known to be whole, and three newer with no
/// marks.
const ASIDE_AT: [u64; 5] = [100, 200, 300, 400, 500];

/// Copies the database backup in `to` five times, set aside as
/// `nex.<at>.old`, every file and folder synced.
fn make_asides(to: &Path) -> Result<Vec<(u64, u64)>, String> {
    let nex = to.join("nex");
    let position = std::fs::read_to_string(nex.join(wasp::backup::GOOD))
        .map_err(text)?
        .lines()
        .next()
        .unwrap_or("")
        .to_owned();
    let mut out = Vec::new();
    for at in ASIDE_AT {
        let old = to.join(format!("nex.{at}.old"));
        copy_dir_synced(&nex, &old)?;
        match at {
            100 => {}
            200 => write_synced(
                &old.join(wasp::backup::GOOD),
                &format!("{position}\nnot known to be whole\n"),
            )?,
            _ => remove_synced(&old.join(wasp::backup::GOOD))?,
        }
        out.push((at, fingerprint(&old)));
    }
    sync_dir(to);
    Ok(out)
}

// ----- the check ---------------------------------------------------------------

/// What the acknowledgements say.
struct Model {
    /// Items made.
    made: BTreeSet<usize>,
    /// The item under way, if one is.
    under_way: Option<usize>,
    /// Each pass tried, in order: its number, the items made before it,
    /// the database's position, and whether it returned finished.
    passes: Vec<(u32, usize, u64, Option<bool>)>,
    /// What the backup from before marks held, once it was in place.
    old: Option<u64>,
    /// The workload said it was taking pass 0's mark away, and named the
    /// base file it would take out (`--from unreadable`).
    mark_try: Option<Option<String>>,
    /// The workload said it was taking that base file out.
    base_try: bool,
    /// `--from unreadable`, and the old backup has that base file out: it
    /// can't be read. Until then it is an old backup like `--from old`'s.
    broken: bool,
    /// The copies set aside, once they were in place.
    asides: Option<Vec<(u64, u64)>>,
    /// The restore of `--from restore` began.
    restore_try: bool,
    /// It returned.
    restored: bool,
}

impl Model {
    fn of(acked: &[Ack]) -> Model {
        let mut m = Model {
            made: BTreeSet::new(),
            under_way: None,
            passes: Vec::new(),
            old: None,
            mark_try: None,
            base_try: false,
            broken: false,
            asides: None,
            restore_try: false,
            restored: false,
        };
        for a in acked {
            match a {
                Ack::ItemTry(k) => m.under_way = Some(*k),
                Ack::Item(k) => {
                    m.made.insert(*k);
                    m.under_way = None;
                }
                Ack::PassTry { n, items, position } => {
                    m.passes.push((*n, *items, *position, None));
                }
                Ack::Pass { n, finished } => {
                    if let Some(p) = m.passes.iter_mut().find(|p| p.0 == *n) {
                        p.3 = Some(*finished);
                    }
                }
                Ack::Old { print } => {
                    m.old = Some(*print);
                    m.broken = from() == UNREADABLE;
                }
                Ack::MarkTry { victim } => m.mark_try = Some(victim.clone()),
                Ack::BaseTry => m.base_try = true,
                Ack::Asides(a) => m.asides = Some(a.clone()),
                Ack::RestoreTry => m.restore_try = true,
                Ack::Restored => m.restored = true,
                Ack::Ready
                | Ack::Closed
                | Ack::EarlierTry
                | Ack::Earlier { .. }
                | Ack::UpgradeTry
                | Ack::Upgraded
                | Ack::BackTry { .. }
                | Ack::Back
                | Ack::UpgradeAgainTry
                | Ack::UpgradedAgain => {}
            }
        }
        m
    }

    /// The newest pass that returned finished and whose backup a restore
    /// can still read: with `--from unreadable`, not pass 0, whose backup
    /// was then made unreadable.
    fn last_good(&self) -> Option<(u32, usize, u64)> {
        self.passes
            .iter()
            .filter(|p| p.3 == Some(true))
            .filter(|p| !(self.broken && self.old.is_some() && p.0 == 0))
            .map(|p| (p.0, p.1, p.2))
            .next_back()
    }

    /// Whether a pass that finished left a mark not noted (one known to be
    /// whole): with `--from old`, pass 0's was taken away.
    fn whole_exists(&self) -> bool {
        self.passes
            .iter()
            .filter(|p| p.3 == Some(true))
            .any(|p| !(matches!(from(), OLD | UNREADABLE) && self.old.is_some() && p.0 == 0))
    }

    /// The pass under way, if one is.
    fn pass_under_way(&self) -> Option<(u32, usize, u64)> {
        self.passes
            .last()
            .filter(|p| p.3.is_none())
            .map(|p| (p.0, p.1, p.2))
    }

    /// Where a restore may go, and what it must hold there: the newest
    /// finished pass; the pass under way when a mark (`mark`) landed at
    /// its commit; after a second crash, the start leg's pass when its
    /// mark landed (the site at `now`, holding `items_now`).
    fn may_go(
        &self,
        mark: Option<u64>,
        now: u64,
        items_now: &BTreeSet<usize>,
    ) -> Vec<(String, u64, BTreeSet<usize>)> {
        let mut may = Vec::new();
        if let Some((n, made, position)) = self.last_good() {
            may.push((format!("pass {n}"), position, (0..made).collect()));
        }
        if let Some((n, made, position)) = self.pass_under_way()
            && mark == Some(position)
        {
            may.push((
                format!("pass {n}, under way"),
                position,
                (0..made).collect(),
            ));
        }
        if SECOND.load(Ordering::Relaxed) && mark == Some(now) {
            may.push(("the start leg's pass".to_owned(), now, items_now.clone()));
        }
        // The next start's own pass, at the database's position once it
        // opened (it makes no items), never below the last finished pass
        // before the stop, holding every item acknowledged before it.
        if RESTART_LEG.load(Ordering::Relaxed)
            && mark == Some(now)
            && self.last_good().is_none_or(|(_, _, p)| now >= p)
        {
            may.push(("the next start's pass".to_owned(), now, self.made.clone()));
        }
        // A stop's own pass that finished: at the database's position at the
        // stop, never below the last finished pass before it, holding every
        // item acknowledged before the stop.
        if STOP_OWN_PASS.load(Ordering::Relaxed)
            && mark == Some(now)
            && self.last_good().is_none_or(|(_, _, p)| now >= p)
        {
            may.push(("the stop's own pass".to_owned(), now, self.made.clone()));
        }
        may
    }
}

/// First-crash states seen, by what their files hold.
static FIRSTS: Mutex<BTreeSet<u64>> = Mutex::new(BTreeSet::new());
/// By where the first crash fell: the first-crash states, and the checks
/// after a second crash.
#[allow(clippy::type_complexity)]
static PHASES: Mutex<BTreeMap<String, (BTreeSet<u64>, usize, usize)>> = Mutex::new(BTreeMap::new());
/// What the restore leg found.
static OUTCOMES: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());
static SCRATCH: AtomicUsize = AtomicUsize::new(0);
/// Whether this check runs on a state a second crash left.
static SECOND: AtomicBool = AtomicBool::new(false);
/// Whether this check runs on what the next start after a stop left,
/// whose own passes the acknowledgements don't hold.
pub(crate) static RESTART_LEG: AtomicBool = AtomicBool::new(false);
/// After a stop that made no pass of its own: the next start's first pass
/// must have finished, so a restore goes to the database's position and
/// holds everything acknowledged before the stop.
pub(crate) static RESTORE_AT_NOW: AtomicBool = AtomicBool::new(false);
/// The first stop finished a pass of its own: a restore may go to the
/// database's position at the stop, when the folder's mark names it.
pub(crate) static STOP_OWN_PASS: AtomicBool = AtomicBool::new(false);

fn outcome(what: impl Into<String>) {
    *OUTCOMES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(what.into())
        .or_default() += 1;
}

/// Where the crash fell, by the last mark before it.
fn phase(acked: &[Ack]) -> String {
    match acked.last() {
        None => "before the site opened".to_owned(),
        Some(Ack::Ready) => "after the site opened".to_owned(),
        Some(Ack::ItemTry(k) | Ack::Item(k)) => format!("in round {}", k / PER_ROUND),
        Some(Ack::PassTry { n, .. }) => format!("during pass {n}"),
        Some(Ack::Pass { n, .. }) => format!("after pass {n}"),
        Some(Ack::Old { .. }) => "after the backup from before marks was in place".to_owned(),
        Some(Ack::MarkTry { .. }) => "taking pass 0's mark away".to_owned(),
        Some(Ack::BaseTry) => "taking a base file out".to_owned(),
        Some(Ack::Asides(_)) => "after the copies were set aside".to_owned(),
        Some(Ack::Closed) => "after the close".to_owned(),
        Some(Ack::RestoreTry) => "during the restore".to_owned(),
        Some(Ack::Restored) => "after the restore".to_owned(),
        Some(Ack::EarlierTry) => "while the earlier build made the site".to_owned(),
        Some(Ack::Earlier { .. }) => "after the earlier build closed the site".to_owned(),
        Some(Ack::UpgradeTry) => "during the upgrade step".to_owned(),
        Some(Ack::Upgraded) => "after the upgrade step".to_owned(),
        Some(Ack::BackTry { .. }) => "while the earlier build ran again".to_owned(),
        Some(Ack::Back) => "after the earlier build ran again".to_owned(),
        Some(Ack::UpgradeAgainTry) => "during the upgrade step again".to_owned(),
        Some(Ack::UpgradedAgain) => "after the upgrade step again".to_owned(),
    }
}

/// Each crash state: the site's data, then the restore leg on the backup
/// folder as the cut left it, then the start leg.
fn check(dir: &Path, acked: &[Ack], sealed: bool) -> Result<(), String> {
    let marker = dir.join("outage-check-ran");
    let second = marker.exists();
    SECOND.store(second, Ordering::Relaxed);
    CHECKS.fetch_add(1, Ordering::Relaxed);
    let print = (!second).then(|| fingerprint(dir));
    let p = phase(acked);
    p.clone_into(&mut PLACE.lock().unwrap_or_else(|p| p.into_inner()));
    {
        let mut phases = PHASES.lock().unwrap_or_else(|p| p.into_inner());
        let entry = phases.entry(p).or_default();
        match print {
            Some(print) => {
                entry.0.insert(print);
                entry.2 += 1;
                FIRSTS
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .insert(print);
            }
            None => entry.1 += 1,
        }
    }
    if upgrading() {
        #[cfg(not(feature = "earlier"))]
        return upgrade::check(dir, acked);
        #[cfg(feature = "earlier")]
        return Err("--from upgrade is not for the earlier build".to_owned());
    }
    if !acked.contains(&Ack::Ready) {
        return Ok(());
    }
    let mut m = Model::of(acked);
    // With --from old or unreadable, after pass 0 the workload says it is
    // taking pass 0's mark away, then (unreadable) a base file out, each
    // synced after it says so. A mark or file is gone only after its own
    // acknowledgement; with the mark gone, the folder holds the old backup
    // as the workload made it, kept beside it for a second crash to find.
    let old_print = dir.join("outage-old-print");
    if matches!(from(), OLD | UNREADABLE) && m.old.is_none() {
        let nex = dir.join("backup").join("nex");
        if second {
            let kept = std::fs::read_to_string(&old_print).unwrap_or_default();
            let mut kept = kept.split_whitespace();
            m.old = kept.next().and_then(|t| t.parse().ok());
            m.broken = kept.next() == Some("broken");
        } else if m.passes.iter().any(|p| p.0 == 0 && p.3 == Some(true)) {
            let good_gone = !nex.join(wasp::backup::GOOD).exists();
            if good_gone && m.mark_try.is_none() {
                return Err(
                    "pass 0 finished, and its mark is gone with the workload not taking it away"
                        .to_owned(),
                );
            }
            if let Some(Some(victim)) = &m.mark_try {
                if !m.base_try && !nex.join(victim).exists() {
                    return Err(format!(
                        "the backup's {victim} is gone with the workload not taking it out"
                    ));
                }
            }
            if good_gone {
                let print = fingerprint(&nex);
                m.broken = matches!(&m.mark_try, Some(Some(v)) if !nex.join(v).exists())
                    || planted("log-gone");
                let broken = if m.broken { " broken" } else { "" };
                write_synced(&old_print, &format!("{print}{broken}\n"))?;
                m.old = Some(print);
                outcome("cut taking pass 0's mark away, with the mark gone");
            } else if m.mark_try.is_some() {
                outcome("cut taking pass 0's mark away, with the mark still there");
            }
        }
    }
    write_synced(&marker, "1\n")?;
    // A planted fault for the next start's pass, or for a stop's own pass:
    // its mark names a commit past the database's, and the check must
    // refuse it.
    let plant_ahead = (RESTART_LEG.load(Ordering::Relaxed)
        && env::var("OUTAGE_PLANT_RESTART").as_deref() == Ok("mark-ahead"))
        || (STOP_OWN_PASS.load(Ordering::Relaxed)
            && env::var("OUTAGE_PLANT_STOP").as_deref() == Ok("mark-ahead"));
    if plant_ahead
        && let Some((at, _)) = read_good(&dir.join("backup"))
    {
        write_synced(
            &dir.join("backup").join("nex").join(wasp::backup::GOOD),
            &format!("{}\n", at + 1),
        )?;
    }
    let site = Site::open(dir, sealed)?;
    let outcome_of = (|| {
        let now = site.db.position();
        let items = site.items()?;
        data_holds(&m, &items)?;
        let to = dir.join("backup");
        invariants(&to, &m)?;
        // Once the restore of `--from restore` began, the backup is the
        // last pass's, closed: the restore cut is what is checked.
        if !m.restore_try {
            if !m.passes.is_empty() {
                restore_leg(dir, &m, now, &items, sealed)?;
            }
            start_leg(&site, dir, &m, &items, sealed)?;
        }
        // After the known limit of --plant running-left is reported, what
        // the pass left is not judged.
        if planted("running-left") && m.broken {
            return Ok(());
        }
        invariants(&to, &m)
    })();
    let closed = site.close();
    outcome_of?;
    closed?;
    if m.restore_try {
        restore_cut(dir, &m, sealed)?;
    }
    Ok(())
}

/// The site's own data after the crash: every item made is there whole,
/// the one under way there or not, and nothing else.
fn data_holds(m: &Model, items: &BTreeSet<usize>) -> Result<(), String> {
    if let Some(k) = m.made.iter().find(|k| !items.contains(k)) {
        return Err(format!(
            "item {k} was made, and the site no longer holds it"
        ));
    }
    if let Some(k) = items
        .iter()
        .find(|k| !m.made.contains(k) && m.under_way != Some(**k))
    {
        return Err(format!("the site holds item {k}, never made"));
    }
    Ok(())
}

/// What holds in the folder in every state:
/// - a backup set aside as unreadable is never written into: it holds what
///   the backup from before marks held; and that backup is never lost: in
///   `nex` as it was, set aside as unreadable, or set aside as `.old`;
/// - the copies set aside that a prune must keep are there as they were:
///   the newest whole one, the newest noted, and the newest two.
fn invariants(to: &Path, m: &Model) -> Result<(), String> {
    if let Some(old) = m.old.filter(|_| m.broken) {
        let mut seen = false;
        for (name, path) in entries(to) {
            if name.starts_with("nex.") && name.ends_with(".unreadable") {
                if fingerprint(&path) != old {
                    return Err(format!("{name} was written into"));
                }
                seen = true;
            } else if (name == "nex" || name.starts_with("nex.") && name.ends_with(".old"))
                && fingerprint(&path) == old
            {
                seen = true;
            }
        }
        if !seen {
            return Err("the backup from before marks is gone from the folder".to_owned());
        }
    }
    if let Some(asides) = &m.asides {
        // The copies set aside now, newest first: time, whether it holds a
        // backup, a finished mark, and one known to be whole.
        let mut now: Vec<(u64, bool, bool)> = entries(to)
            .into_iter()
            .filter_map(|(name, path)| {
                let at: u64 = name
                    .strip_prefix("nex.")?
                    .strip_suffix(".old")?
                    .parse()
                    .ok()?;
                path.join("BACKUP").exists().then(|| {
                    let good = std::fs::read_to_string(path.join(wasp::backup::GOOD)).ok();
                    let whole = good
                        .as_ref()
                        .is_some_and(|g| !g.lines().any(|l| l.trim() == "not known to be whole"));
                    (at, good.is_some(), whole)
                })
            })
            .collect();
        now.sort_by_key(|c| std::cmp::Reverse(c.0));
        let newer = |at: u64, kind: &dyn Fn(&(u64, bool, bool)) -> bool| {
            now.iter().filter(|c| c.0 > at && kind(c)).count()
        };
        for (at, print) in asides {
            let old = to.join(format!("nex.{at}.old"));
            if old.exists() {
                // Changed only by a prune that has it going (`.pruning`).
                if fingerprint(&old) != *print {
                    return Err(format!("nex.{at}.old changed and is still there"));
                }
                continue;
            }
            // Gone: a prune may remove it only when it is not the newest
            // known to be whole, the newest with a finished mark, nor one
            // of the newest two.
            let kept_for = match at {
                100 if newer(100, &|c| c.2) == 0 => Some("the newest known to be whole"),
                200 if newer(200, &|c| c.1) == 0 => Some("the newest with a finished mark"),
                _ if newer(*at, &|_| true) < 2 => Some("one of the newest two"),
                _ => None,
            };
            if let Some(why) = kept_for {
                return Err(format!(
                    "nex.{at}.old is gone, and a prune keeps it ({why})"
                ));
            }
        }
        // A copy known to be whole is always left: the folder's own, or one
        // set aside.
        let own = read_good(to).is_some_and(|(_, noted)| !noted)
            && to.join("nex").join("BACKUP").exists();
        if !own && !now.iter().any(|c| c.2) {
            return Err("no copy known to be whole is left in the folder".to_owned());
        }
    }
    Ok(())
}

/// The restore leg, on the backup folder exactly as the cut left it:
/// `wasp restore --verify`, then `wasp restore` into a new folder off the
/// device. Neither changes the folder.
///
/// - With no pass finished (and no backup from before marks that reads),
///   a restore may refuse; when the newest pass was cut short, with its
///   "no backup before it ran to its end" message, and the new folder gets
///   no database.
/// - Else it restores a finished pass: the newest whose mark landed. That
///   is the newest pass that returned finished, or the one under way when
///   its mark landed (or, after a second crash, the start leg's), never a
///   pass cut short before it. The restored site opens and holds every
///   item made before that pass began, each whole, and nothing never made.
/// - Once a pass finished whole, no restore says "not known to be whole".
/// - `wasp account cleanup`, then `--clear`, run clean on what it restored.
fn restore_leg(
    dir: &Path,
    m: &Model,
    now: u64,
    items_now: &BTreeSet<usize>,
    sealed: bool,
) -> Result<(), String> {
    let to = dir.join("backup");
    let secret = sealed.then(|| dir.join("gate.key"));
    let before = fingerprint(&to);
    let before_files = file_prints(&to);
    let before_bytes = all_prints(&to);
    let wal_before = wal_bytes(&to);
    let wal_times_before = wal_times(&to);
    let point_before = wasp::backup::restore_point(&to).ok();
    let verified = wasp::backup::verify(&to, secret.as_deref());
    let scratch = scratch_dir();
    let restored = restore_whole(&to, &scratch, secret.as_deref());
    let result = (|| {
        if fingerprint(&to) != before {
            let after = file_prints(&to);
            let changed: Vec<&String> = before_files
                .iter()
                .filter(|(f, p)| after.get(*f) != Some(p))
                .map(|(f, _)| f)
                .chain(after.keys().filter(|f| !before_files.contains_key(*f)))
                .collect();
            if !changed.iter().all(|f| is_wal(f)) || READ_ONLY_RESTORE.load(Ordering::Relaxed) {
                return Err(format!(
                    "a restore or its check changed the backup folder: {changed:?}"
                ));
            }
            let may: Vec<u64> = m
                .may_go(read_good(&to).map(|g| g.0), now, items_now)
                .iter()
                .map(|(_, p, _)| *p)
                .collect();
            let cut = wal_cut(dir, &to, &wal_before, point_before.as_ref(), &may, sealed)?;
            outcome(
                "a restore or its check cut the end off the backup's log (nex-db), with the \
                 restore point and the database restored the same",
            );
            WAL_CUT_BYTES.fetch_add(cut, Ordering::Relaxed);
        }
        // The fingerprints above read bytes only: a log file with the same
        // bytes and a new time was written back as it was, counted apart
        // from one shortened.
        let wal_now = wal_bytes(&to);
        let times_now = wal_times(&to);
        let rewritten = wal_before
            .iter()
            .filter(|(f, b)| {
                wal_now.get(*f) == Some(b) && times_now.get(*f) != wal_times_before.get(*f)
            })
            .count();
        if rewritten > 0 && READ_ONLY_RESTORE.load(Ordering::Relaxed) {
            return Err(
                "a restore or its check wrote the backup's log back, the same bytes at a new time"
                    .to_owned(),
            );
        }
        if rewritten > 0 {
            outcome(
                "a restore or its check wrote the backup's log back with the same bytes, a new \
                 time (nex-db)",
            );
        }
        let after_bytes = all_prints(&to);
        let others = |m: &BTreeMap<String, u64>| -> BTreeMap<String, u64> {
            m.iter()
                .filter(|(f, _)| !is_wal(f))
                .map(|(f, p)| (f.clone(), *p))
                .collect()
        };
        if others(&after_bytes) != others(&before_bytes) {
            let changed: Vec<&String> = before_bytes
                .iter()
                .filter(|(f, p)| after_bytes.get(*f) != Some(p))
                .map(|(f, _)| f)
                .chain(
                    after_bytes
                        .keys()
                        .filter(|f| !before_bytes.contains_key(*f)),
                )
                .collect();
            if READ_ONLY_RESTORE.load(Ordering::Relaxed) {
                return Err(format!(
                    "a restore or its check wrote in the backup folder: {changed:?}"
                ));
            }
            outcome("a restore or its check rewrote nex-db's LOCK or synced files in the backup");
        } else {
            outcome("the backup folder byte for byte as it was after the restore");
        }
        let good = read_good(&to);
        let running = to.join(wasp::backup::RUNNING).exists();
        let said = match (&verified, restored) {
            (Ok(_), Ok(said)) => said,
            (Err(v), Err(r)) => {
                if planted("aside-unreadable") {
                    if all_prints(&to) != before_bytes {
                        return Err("a restore that refused changed the backup folder".to_owned());
                    }
                    if scratch.read_dir().is_ok_and(|mut d| d.next().is_some()) {
                        return Err(
                            "a restore that refused left something in the new folder".to_owned()
                        );
                    }
                    for (who, said) in [("the restore", &r), ("--verify", v)] {
                        if !said.contains(UNREADABLE_ASIDE) {
                            return Err(format!(
                                "{who} refused without naming the copy set aside as damaged, \
                                 {UNREADABLE_ASIDE}: {said}"
                            ));
                        }
                    }
                    outcome("refused, naming the copy set aside as damaged");
                    return Ok(());
                }
                if let Some(copy) = aside_refusal(
                    dir,
                    &to,
                    &scratch,
                    (m, now, items_now),
                    sealed,
                    &before_bytes,
                    &r,
                    v,
                )? {
                    outcome(format!(
                        "refused, naming the set-aside copy; restored from it by its path, \
                         whole ({copy})"
                    ));
                    return Ok(());
                }
                // A state wasp no longer makes (see --plant running-left):
                // a running mark over the old backup that reads, unread. A
                // restore can't tell it from a new base cut short, so a
                // refusal naming that, leaving nothing, is taken there only.
                if planted("running-left")
                    && !m.broken
                    && running
                    && good.is_none()
                    && r.contains("cut short")
                    && v.contains("cut short")
                    && scratch.read_dir().map_or(true, |mut d| d.next().is_none())
                {
                    outcome(
                        "refused the old backup nobody read under a left-over running mark, \
                         naming it as cut short",
                    );
                    return Ok(());
                }
                if m.last_good().is_some() {
                    return Err(format!(
                        "pass {} finished, and the folder refuses a restore: {r} (and \
                         --verify: {v})",
                        m.last_good().map_or(0, |g| g.0)
                    ));
                }
                if good.is_some() && to.join("nex").join("BACKUP").exists() {
                    return Err(format!(
                        "the folder holds a finished mark, and refuses a restore: {r}"
                    ));
                }
                if running
                    && !m.broken
                    && !r.contains("ran to its end")
                    && !r.contains("holds no backup")
                {
                    return Err(format!(
                        "the newest pass was cut short, and the restore refuses another way: {r}"
                    ));
                }
                if scratch
                    .join("nex")
                    .read_dir()
                    .is_ok_and(|mut d| d.next().is_some())
                {
                    // nex-db failing partway through a backup it can't
                    // read: counted, and told apart from a refusal by the
                    // marks, which must leave nothing.
                    if m.broken
                        && good.is_none()
                        && !running
                        && !STRICT_RESTORE.load(Ordering::Relaxed)
                    {
                        outcome(
                            "refused, failing to read the backup from before marks, and left \
                             a half-restored database in the new folder",
                        );
                        return Ok(());
                    }
                    return Err(format!(
                        "a restore that refused left a database behind: {r}"
                    ));
                }
                if STRICT_RESTORE.load(Ordering::Relaxed)
                    && scratch.read_dir().is_ok_and(|mut d| d.next().is_some())
                {
                    return Err(format!(
                        "a restore that refused left {:?} in the new folder",
                        entries(&scratch)
                            .into_iter()
                            .map(|(n, _)| n)
                            .collect::<Vec<_>>()
                    ));
                }
                if planted("log-gone") && !(r.contains("NEX-1007") || r.contains("damage")) {
                    return Err(format!(
                        "a restore of the old backup whose first log file is gone refused \
                         without naming the damage: {r}"
                    ));
                }
                outcome("refused, with no finished pass");
                return Ok(());
            }
            (Ok(v), Err(r)) => {
                return Err(format!(
                    "--verify accepts the folder ({v}), and a restore refuses it: {r}"
                ));
            }
            (Err(v), Ok(said)) => {
                return Err(format!(
                    "a restore takes the folder ({said}), and --verify refuses it: {v}"
                ));
            }
        };
        if m.whole_exists() && said.contains("not known to be whole") {
            return Err(format!(
                "a pass finished whole, and the restore went to one not known to be whole: {said}"
            ));
        }
        let site = Site::open(&scratch, sealed).map_err(|e| format!("the restored site: {e}"))?;
        let opened = (|| {
            let at = site.db.position();
            let items = site.items().map_err(|e| format!("restored: {e}"))?;
            // Where it may go, and what it must hold there.
            let mark_at = good.as_ref().map(|g| g.0);
            let may = m.may_go(mark_at, now, items_now);
            if RESTORE_AT_NOW.load(Ordering::Relaxed) && at != now {
                return Err(format!(
                    "after a stop that made no pass of its own, the next start's pass should \
                     have finished: the restore went to commit {at}, the database is at {now}"
                ));
            }
            let Some((which, _, must)) = may.iter().find(|(_, p, _)| *p == at) else {
                return Err(format!(
                    "the restore went to commit {at}; the finished passes it may go to are \
                     {:?} (the folder's mark: {mark_at:?}, its running mark: {running})",
                    may.iter().map(|(w, p, _)| (w, p)).collect::<Vec<_>>()
                ));
            };
            if let Some(mark) = mark_at
                && mark != at
            {
                return Err(format!(
                    "the restore went to commit {at}, and the folder's newest mark is {mark}"
                ));
            }
            if let Some(k) = must.iter().find(|k| !items.contains(k)) {
                return Err(format!(
                    "the restore went to {which}, and lacks item {k}, made before it began"
                ));
            }
            if let Some(k) = items
                .iter()
                .find(|k| !m.made.contains(k) && m.under_way != Some(**k))
            {
                return Err(format!("the restore holds item {k}, never made"));
            }
            cleanup_clean(&site)?;
            outcome(format!(
                "restored {}{}",
                if which.contains("under way") {
                    "the pass under way, its mark landed"
                } else if which.contains("start leg") {
                    "the start leg's pass, its mark landed"
                } else if m.pass_under_way().is_some() {
                    "the pass before the one cut short"
                } else {
                    "the newest pass"
                },
                if said.contains("not known to be whole") {
                    ", noted as not known to be whole"
                } else {
                    ""
                }
            ));
            Ok(())
        })();
        let closed = site.close();
        opened?;
        closed
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

/// Bytes a restore or its check cut off the end of the backup's log.
static WAL_CUT_BYTES: AtomicU64 = AtomicU64::new(0);

/// A file of the backup's log, as a path inside the backup folder.
fn is_wal(f: &str) -> bool {
    f.starts_with("nex/log/") && f.ends_with(".wal")
}

/// When each file of the backup's log was last written.
fn wal_times(to: &Path) -> BTreeMap<String, std::time::SystemTime> {
    files_under(&to.join("nex").join("log"))
        .into_iter()
        .filter_map(|p| {
            let rel = p
                .strip_prefix(to)
                .ok()?
                .to_string_lossy()
                .replace('\\', "/");
            let at = std::fs::metadata(&p).and_then(|m| m.modified()).ok()?;
            is_wal(&rel).then_some((rel, at))
        })
        .collect()
}

/// The bytes of each file of the backup's log.
fn wal_bytes(to: &Path) -> BTreeMap<String, Vec<u8>> {
    files_under(&to.join("nex").join("log"))
        .into_iter()
        .filter_map(|p| {
            let rel = p
                .strip_prefix(to)
                .ok()?
                .to_string_lossy()
                .replace('\\', "/");
            is_wal(&rel).then(|| Some((rel, std::fs::read(&p).ok()?)))?
        })
        .collect()
}

/// A restore or its check changed the backup's log: counted (and how much
/// it cut, returned) only with each file afterwards an exact prefix of what
/// it was, the restore point the same, and a restore of a copy of the
/// folder as it was giving the same database as a restore of the folder
/// now; with a running mark left by a pass a crash cut, that database at
/// one of `may` (the newest finished pass, or one whose mark landed).
/// Anything else fails. No pass is under way while the check runs this:
/// it runs none.
fn wal_cut(
    dir: &Path,
    to: &Path,
    before: &BTreeMap<String, Vec<u8>>,
    point_before: Option<&wasp::backup::RestorePoint>,
    may: &[u64],
    sealed: bool,
) -> Result<u64, String> {
    let after = wal_bytes(to);
    let mut cut = 0u64;
    for (f, b) in before {
        match after.get(f) {
            Some(a) if a.len() <= b.len() && b.starts_with(a) => cut += (b.len() - a.len()) as u64,
            Some(a) if a.len() > b.len() => {
                return Err(format!(
                    "a restore or its check made the backup's {f} longer"
                ));
            }
            Some(_) => {
                return Err(format!(
                    "a restore or its check changed the backup's {f}, not only cut its end off"
                ));
            }
            None => return Err(format!("a restore or its check removed the backup's {f}")),
        }
    }
    if let Some(f) = after.keys().find(|f| !before.contains_key(*f)) {
        return Err(format!("a restore or its check made {f} in the backup"));
    }
    let point_after = wasp::backup::restore_point(to).ok();
    if point_before != point_after.as_ref() {
        return Err(format!(
            "a restore or its check cut the backup's log, and its restore point went from \
             {point_before:?} to {point_after:?}"
        ));
    }
    let copy = env::temp_dir().join(format!("outage-wasp-log-copy-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&copy);
    let result = (|| {
        copy_dir_synced(to, &copy)?;
        for (f, b) in before {
            std::fs::write(copy.join(f), b).map_err(text)?;
        }
        let secret = sealed.then(|| dir.join("gate.key"));
        let was = restored_tally(&copy, secret.as_deref(), sealed)?;
        let now = restored_tally(to, secret.as_deref(), sealed)?;
        if was != now {
            return Err(format!(
                "a restore or its check cut the backup's log: a copy as it was restores to \
                 {was:?}, the folder now to {now:?}"
            ));
        }
        if to.join(wasp::backup::RUNNING).exists() && !may.contains(&now.0) {
            return Err(format!(
                "a restore or its check cut the log of a backup a crash cut short, and it \
                 restores to commit {}, not the newest finished pass ({may:?})",
                now.0
            ));
        }
        Ok(cut)
    })();
    let _ = std::fs::remove_dir_all(&copy);
    result
}

/// Restores `backup` into a new folder and opens it: its position and the
/// items it holds.
fn restored_tally(
    backup: &Path,
    secret: Option<&Path>,
    sealed: bool,
) -> Result<(u64, BTreeSet<usize>), String> {
    let scratch = scratch_dir();
    let result = (|| {
        restore_whole(backup, &scratch, secret)
            .map_err(|e| format!("{}: {e}", backup.display()))?;
        let site = Site::open(&scratch, sealed)?;
        let held = site.items().map(|i| (site.db.position(), i));
        site.close()?;
        held
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

/// `wasp restore` of `backup` into `into`, taken only whole: what it said.
fn restore_whole(backup: &Path, into: &Path, secret: Option<&Path>) -> Result<String, String> {
    let r = wasp::backup::restore(backup, into, secret)?;
    if r.whole() {
        Ok(r.to_string())
    } else {
        Err(format!("the restore is not whole: {r}"))
    }
}

/// The folder `--from restore` restores into, beside the site's own.
const RESTORED: &str = "restored";

/// With `--from restore`: the backup folder as the restore found it (what
/// each file holds, its log's bytes, its restore point), kept by the
/// workload for the check, which runs in the same process.
type BackupAsFound = (
    BTreeMap<String, u64>,
    BTreeMap<String, Vec<u8>>,
    Option<wasp::backup::RestorePoint>,
    BTreeMap<String, SystemTime>,
);
static RESTORE_FROM: Mutex<Option<BackupAsFound>> = Mutex::new(None);

/// `--from restore`, once `wasp restore` began, on the folders exactly as
/// the cut left them:
/// - the backup is as the restore found it (a cut of its log's end by
///   nex-db is counted on the terms of [`wal_cut`]);
/// - the new folder's database is there whole or not there at all: when it
///   is there, so are the master secret (sealed), every audit file and
///   every file sent in chat the backup holds, byte for byte, and the site
///   opens at the last pass's commit with every item made before it, each
///   original whole;
/// - with no database there and the restore's own folder left beside it,
///   a start refuses, naming that folder, and opens nothing;
/// - with no database there, a second restore into the same folder works
///   and gives the same whole folder, the backup still as it was;
/// - once the restore returned, the database is there.
fn restore_cut(dir: &Path, m: &Model, sealed: bool) -> Result<(), String> {
    let to = dir.join("backup");
    let data = dir.join(RESTORED);
    let secret = sealed.then(|| dir.join("gate.key"));
    let (prints, wal, point, times) = RESTORE_FROM
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .ok_or("no record of the backup as the restore found it")?;
    let &(n, items, position, _) = m
        .passes
        .iter()
        .rev()
        .find(|p| p.3 == Some(true))
        .ok_or("a restore began with no pass finished")?;
    let unchanged = || {
        backup_as_found(dir, &to, &prints, &wal, point.as_ref(), position, sealed)?;
        // Bytes only, above: a log file with the same bytes and a new time
        // was written back as it was, counted apart from one shortened.
        let now = wal_bytes(&to);
        let times_now = wal_times(&to);
        let rewritten = wal
            .iter()
            .any(|(f, b)| now.get(f) == Some(b) && times_now.get(f) != times.get(f));
        if rewritten && READ_ONLY_RESTORE.load(Ordering::Relaxed) {
            return Err(
                "a restore wrote the backup's log back, the same bytes at a new time".to_owned(),
            );
        }
        if rewritten {
            outcome(
                "a restore wrote the backup's log back with the same bytes, a new time (nex-db)",
            );
        }
        Ok::<(), String>(())
    };
    unchanged()?;
    let nex = data.join("nex");
    let has_db = |nex: &Path| nex.read_dir().is_ok_and(|mut d| d.next().is_some());
    let left: Vec<String> = entries(&data)
        .into_iter()
        .map(|(name, _)| name)
        .filter(|name| name.starts_with("nex.restoring-"))
        .collect();
    if has_db(&nex) {
        restored_whole(dir, &data, &to, (n, items, position), sealed)?;
        outcome(if m.restored {
            "restore returned: the new folder whole"
        } else {
            "cut in the restore after its database moved in: the new folder whole"
        });
        if !left.is_empty() {
            outcome("a restore's own folder, from one cut before, left beside a whole one");
        }
        return Ok(());
    }
    if m.restored {
        return Err("the restore returned, and the new folder holds no database".to_owned());
    }
    if left.is_empty() {
        outcome("cut in the restore before its own folder was on the disk");
    } else {
        let key = match &secret {
            Some(s) => Some(wasp::secret::derive(
                &*wasp::secret::read(s)?,
                wasp::secret::DATABASE_KEY,
            )?),
            None => None,
        };
        match NexDb::open_keyed(&nex, Duration::ZERO, key.as_deref()) {
            Ok(db) => {
                let _ = db.close(Duration::from_secs(30));
                return Err(format!(
                    "a restore was cut before its database moved in, {left:?} is left, and a \
                     start opens the folder"
                ));
            }
            Err(e) => {
                let e = e.to_string();
                if !e.contains("didn't finish") || !left.iter().any(|l| e.contains(l.as_str())) {
                    return Err(format!(
                        "a restore was cut before its database moved in, {left:?} is left, and \
                         a start refuses without naming it: {e}"
                    ));
                }
            }
        }
        if has_db(&nex) {
            return Err("a start that refused made a database in the new folder".to_owned());
        }
        outcome(
            "cut in the restore before its database moved in: a start refuses, naming its folder",
        );
    }
    let said = restore_whole(&to, &data, secret.as_deref()).map_err(|e| {
        format!("after a restore was cut, a second one into the same folder fails: {e}")
    })?;
    restored_whole(dir, &data, &to, (n, items, position), sealed)
        .map_err(|e| format!("after a restore was cut, the second one: {e}"))?;
    unchanged()?;
    outcome(if said.contains("kept as it was") {
        "a second restore into the same folder, keeping what the first moved in: whole"
    } else {
        "a second restore into the same folder: whole"
    });
    Ok(())
}

/// The backup folder holds what it held when the restore began: every
/// file but nex-db's `LOCK` and `synced` the same, and the log the same or
/// cut on the terms of [`wal_cut`] (counted).
fn backup_as_found(
    dir: &Path,
    to: &Path,
    prints: &BTreeMap<String, u64>,
    wal: &BTreeMap<String, Vec<u8>>,
    point: Option<&wasp::backup::RestorePoint>,
    position: u64,
    sealed: bool,
) -> Result<(), String> {
    let kept = |m: &BTreeMap<String, u64>| -> BTreeMap<String, u64> {
        m.iter()
            .filter(|(f, _)| !f.ends_with("/LOCK") && !f.ends_with("/synced") && *f != "LOCK")
            .map(|(f, p)| (f.clone(), *p))
            .collect()
    };
    let now = kept(&all_prints(to));
    let was = kept(prints);
    if now == was {
        return Ok(());
    }
    let changed: Vec<&String> = was
        .iter()
        .filter(|(f, p)| now.get(*f) != Some(p))
        .map(|(f, _)| f)
        .chain(now.keys().filter(|f| !was.contains_key(*f)))
        .collect();
    if !changed.iter().all(|f| is_wal(f)) || READ_ONLY_RESTORE.load(Ordering::Relaxed) {
        return Err(format!("a restore changed the backup folder: {changed:?}"));
    }
    let cut = wal_cut(dir, to, wal, point, &[position], sealed)?;
    outcome(
        "a restore cut the end off the backup's log (nex-db), with the restore point and the \
         database restored the same",
    );
    WAL_CUT_BYTES.fetch_add(cut, Ordering::Relaxed);
    Ok(())
}

/// The folder `data` a restore of `to` made is whole: the master secret
/// (sealed), every audit file and every file sent in chat the backup holds,
/// byte for byte, and a site that opens at pass `n`'s commit `position`
/// with the `items` made before it, each original whole.
fn restored_whole(
    dir: &Path,
    data: &Path,
    to: &Path,
    (n, items, position): (u32, usize, u64),
    sealed: bool,
) -> Result<(), String> {
    if sealed
        && std::fs::read(data.join("gate.key")).ok() != std::fs::read(dir.join("gate.key")).ok()
    {
        return Err("the restored database is there, and the master secret is not".to_owned());
    }
    let audit = to.join(wasp::audit::BACKUP_FOLDER);
    for (name, path) in entries(&audit) {
        if path.is_file() && std::fs::read(data.join(&name)).ok() != std::fs::read(&path).ok() {
            return Err(format!(
                "the restored database is there, and the audit file {name} is not as the backup \
                 holds it"
            ));
        }
    }
    let blobs = to.join("blobs");
    for f in files_under(&blobs) {
        let rel = f.strip_prefix(&blobs).map_err(text)?;
        if rel.components().any(|c| c.as_os_str() == "tmp") {
            continue;
        }
        if std::fs::read(data.join("blobs").join(rel)).ok() != std::fs::read(&f).ok() {
            return Err(format!(
                "the restored database is there, and blobs/{} is not as the backup holds it",
                rel.to_string_lossy().replace('\\', "/")
            ));
        }
    }
    let site = Site::open(data, sealed).map_err(|e| format!("the restored site: {e}"))?;
    let held = (|| {
        let at = site.db.position();
        if at != position {
            return Err(format!(
                "pass {n} backed up commit {position}, and the restored site is at {at}"
            ));
        }
        let want: BTreeSet<usize> = (0..items).collect();
        let got = site.items()?;
        if got != want {
            return Err(format!(
                "pass {n} held items {want:?}, and the restored site holds {got:?}"
            ));
        }
        tally(&site, false).map(|_| ())
    })();
    let closed = site.close();
    held?;
    closed
}

/// The name of the set-aside copy a message names (`nex.<digits>.old`),
/// if it names one.
/// The copy `--plant aside-unreadable` sets aside as damaged.
const UNREADABLE_ASIDE: &str = "nex.100.unreadable";

fn named_aside(text: &str) -> Option<String> {
    let mut rest = text;
    while let Some(i) = rest.find("nex.") {
        let tail = &rest[i + 4..];
        let digits: String = tail.chars().take_while(char::is_ascii_digit).collect();
        if !digits.is_empty() && tail[digits.len()..].starts_with(".old") {
            return Some(format!("nex.{digits}.old"));
        }
        rest = tail;
    }
    None
}

/// A restore that refuses because the newest pass was cut short before
/// it wrote any mark, with the newest finished copy set aside beside it:
/// accepted only when the refused restore and its check changed nothing
/// (in the backup or the new folder), a message naming a copy names that
/// one, and that copy, restored and checked by its path, is whole: at a
/// finished pass's commit, with every item that pass held, every file and
/// the audit file. `None` when the folder is not in that state.
#[allow(clippy::too_many_arguments)]
fn aside_refusal(
    dir: &Path,
    to: &Path,
    scratch: &Path,
    (m, now, items_now): (&Model, u64, &BTreeSet<usize>),
    sealed: bool,
    before_bytes: &BTreeMap<String, u64>,
    r: &str,
    v: &str,
) -> Result<Option<String>, String> {
    let nex = to.join("nex");
    let marked =
        |p: &Path| p.join(wasp::backup::GOOD).exists() || p.join(wasp::backup::ENDED).exists();
    if !to.join(wasp::backup::RUNNING).exists() || marked(&nex) {
        return Ok(None);
    }
    let newest = entries(to)
        .into_iter()
        .filter_map(|(name, path)| {
            let t: u64 = name
                .strip_prefix("nex.")?
                .strip_suffix(".old")?
                .parse()
                .ok()?;
            marked(&path).then_some((t, name, path))
        })
        .max_by_key(|(t, _, _)| *t);
    let Some((_, name, path)) = newest else {
        return Ok(None);
    };
    if all_prints(to) != *before_bytes {
        return Err(format!(
            "a restore that refused, naming the set-aside copy {name}, changed the backup folder"
        ));
    }
    if scratch.read_dir().is_ok_and(|mut d| d.next().is_some()) {
        return Err(format!(
            "a restore that refused, naming the set-aside copy {name}, left something in the \
             new folder"
        ));
    }
    // The refusal names the copy to restore by its path, with the command,
    // and that is the newest finished one: the one checked below.
    let command = format!("wasp restore {} ", path.display());
    for (who, said) in [("a restore", r), ("--verify", v)] {
        match named_aside(said) {
            Some(named) if named != name => {
                return Err(format!(
                    "{who} refused naming the set-aside copy {named}; the newest finished one \
                     is {name}"
                ));
            }
            Some(_) if said.contains(&command) => {}
            _ => {
                return Err(format!(
                    "{who} refused with no command restoring the newest finished set-aside copy \
                     {name} by its path: {said}"
                ));
            }
        }
    }
    let secret = sealed.then(|| dir.join("gate.key"));
    wasp::backup::verify(&path, secret.as_deref())
        .map_err(|e| format!("--verify of the set-aside copy {name} by its path refuses: {e}"))?;
    let into = scratch_dir();
    let result = (|| {
        restore_whole(&path, &into, secret.as_deref())
            .map_err(|e| format!("the set-aside copy {name} does not restore by its path: {e}"))?;
        let site = Site::open(&into, sealed)?;
        let held = (|| {
            let at = site.db.position();
            let items = site
                .items()
                .map_err(|e| format!("restored from {name}: {e}"))?;
            // The newest finished pass, never an older one: a copy of an
            // older pass left alone means wasp lost the newer.
            let mark = std::fs::read_to_string(path.join(wasp::backup::GOOD))
                .or_else(|_| std::fs::read_to_string(path.join(wasp::backup::ENDED)))
                .ok()
                .and_then(|t| t.lines().next()?.trim().parse::<u64>().ok());
            let may = m.may_go(mark, now, items_now);
            let Some((n, _, must)) = may.iter().find(|(_, p, _)| *p == at) else {
                return Err(format!(
                    "the set-aside copy {name} restores to commit {at}; the newest finished \
                     pass is at {:?}",
                    may.iter().map(|(w, p, _)| (w, p)).collect::<Vec<_>>()
                ));
            };
            if let Some(k) = must.iter().find(|k| !items.contains(k)) {
                return Err(format!(
                    "the set-aside copy {name} restores to {n}, and lacks item {k}"
                ));
            }
            let made = &must.len();
            if let Some(k) = items.iter().find(|k| !m.made.contains(k)) {
                return Err(format!(
                    "the set-aside copy {name} holds item {k}, never made"
                ));
            }
            let lines = std::fs::read_to_string(into.join(wasp::audit::FILE))
                .map(|t| t.lines().count())
                .unwrap_or(0);
            if lines < *made {
                return Err(format!(
                    "the set-aside copy {name} restores to {n} with {lines} audit line(s), and \
                     {made} item(s) were made before it"
                ));
            }
            cleanup_clean(&site)
        })();
        let closed = site.close();
        held?;
        closed
    })();
    let _ = std::fs::remove_dir_all(&into);
    result.map(|()| Some(name))
}

/// `log-rule`: the rule for a restore that changed the backup's log, tried
/// on a backup made here. The log as it was carries a torn record's bytes
/// at its end (zeros), and the log after is without them: counted. A byte
/// changed in the middle, a longer file, and an end cut into its last
/// whole record must each fail.
fn log_rule(sealed: bool) -> Result<(), String> {
    let dir = env::temp_dir().join(format!("outage-wasp-log-rule-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).map_err(text)?;
    let result = (|| {
        if sealed {
            new_secret(&dir.join("gate.key"))?;
        }
        let site = Site::open(&dir, sealed)?;
        for k in 0..6 {
            site.make(&dir, k)?;
        }
        let pass = site.pass(&dir);
        site.close()?;
        if !pass.finished {
            return Err(format!("the pass did not finish: {:?}", pass.made));
        }
        let to = dir.join("backup");
        let logs = wal_bytes(&to);
        let (f, whole) = logs
            .iter()
            .max_by_key(|(_, b)| b.len())
            .map(|(f, b)| (f.clone(), b.clone()))
            .ok_or("the backup has no log file")?;
        let at = restored_tally(&to, sealed.then(|| dir.join("gate.key")).as_deref(), sealed)?.0;
        let running = to.join(wasp::backup::RUNNING);
        let mut said = Vec::new();
        let mut try_one = |name: &str, before: Vec<u8>, after: Vec<u8>, may: &[u64], pass: bool| {
            let point = wasp::backup::restore_point(&to).ok();
            let mut was = logs.clone();
            was.insert(f.clone(), before);
            let _ = std::fs::write(to.join(&f), &after);
            let got = wal_cut(&dir, &to, &was, point.as_ref(), may, sealed);
            let _ = std::fs::write(to.join(&f), &whole);
            let ok = got.is_ok() == pass;
            said.push(format!(
                "{} {name}: {}",
                if ok { "as it must:" } else { "WRONG:" },
                match got {
                    Ok(n) => format!("counted, {n} bytes cut"),
                    Err(e) => format!("fails ({e})"),
                }
            ));
            ok
        };
        let mut torn = whole.clone();
        torn.extend(std::iter::repeat_n(0u8, 300));
        let newest = [at];
        let mut ok = try_one(
            "a torn record's bytes cut off the end",
            torn.clone(),
            whole.clone(),
            &newest,
            true,
        );
        let mut middle = whole.clone();
        let half = middle.len() / 2;
        middle[half] ^= 0xFF;
        ok &= try_one(
            "a byte changed in the middle",
            whole.clone(),
            middle,
            &newest,
            false,
        );
        let mut longer = whole.clone();
        longer.extend_from_slice(b"more");
        ok &= try_one(
            "the file made longer",
            whole.clone(),
            longer,
            &newest,
            false,
        );
        let short = whole[..whole.len() - whole.len().min(64)].to_vec();
        ok &= try_one(
            "the end cut into its last whole record",
            whole.clone(),
            short,
            &newest,
            false,
        );
        // A running mark left by a pass a crash cut: the same cut is
        // counted when the folder restores to the newest finished pass,
        // and fails when that pass is a newer one.
        write_synced(&running, "1\n")?;
        ok &= try_one(
            "a torn record's bytes cut off the end, a running mark left over",
            torn.clone(),
            whole.clone(),
            &newest,
            true,
        );
        ok &= try_one(
            "the same, with the newest finished pass newer than the folder restores to",
            torn,
            whole.clone(),
            &[at + 1],
            false,
        );
        remove_synced(&running)?;
        for line in &said {
            println!("{line}");
        }
        if ok {
            Ok(())
        } else {
            Err("the log rule took a change it must fail, or failed one it must count".to_owned())
        }
    })();
    let _ = std::fs::remove_dir_all(&dir);
    result
}

/// `wasp account cleanup`, then `--clear`, on a restored site: both run,
/// and after them nothing is left to clear.
fn cleanup_clean(site: &Site) -> Result<(), String> {
    let auth = NexAuth::new(site.db.clone());
    auth.cleanup(false, false)
        .map_err(|e| format!("`wasp account cleanup` on the restore: {e:?}"))?;
    let cleared = auth
        .cleanup(true, false)
        .map_err(|e| format!("`wasp account cleanup --clear` on the restore: {e:?}"))?;
    if let Some(why) = cleared.refusal() {
        return Err(format!(
            "`wasp account cleanup --clear` on the restore refused: {why}"
        ));
    }
    let left = auth
        .cleanup(false, false)
        .map_err(|e| format!("`wasp account cleanup` after --clear: {e:?}"))?;
    if left.found() != 0 {
        return Err(format!(
            "`wasp account cleanup --clear` on the restore left {} to clear",
            left.found()
        ));
    }
    Ok(())
}

/// The start leg: the site, opened again, runs its next pass, which must
/// finish. Then `wasp restore --verify` of the folder is clean, and a
/// restore of it opens with every item the site holds, and cleanup runs
/// clean on it. With `--from unreadable`, while the backup from before
/// marks is still in `nex` and has not failed a read yet, the next pass
/// fails reading it and leaves it; the one after must finish.
fn start_leg(
    site: &Site,
    dir: &Path,
    m: &Model,
    items: &BTreeSet<usize>,
    sealed: bool,
) -> Result<(), String> {
    let to = dir.join("backup");
    let first_read_left = || {
        m.broken
            && m.old.is_some_and(|old| fingerprint(&to.join("nex")) == old)
            && !to.join("nex.read-tries").exists()
            && !to.join("nex.reading").exists()
            && !to.join(wasp::backup::RUNNING).exists()
    };
    let mut first_read_left_now = first_read_left();
    let unread = m.old.is_some_and(|old| fingerprint(&to.join("nex")) == old)
        && !to.join("nex").join(wasp::backup::GOOD).exists();
    let no_room = planted("no-room") && dir.join("filler").exists();
    // The old backup unread, its mark gone and it can't be read: what the
    // pass after it may leave is a new base beside it, set aside untouched,
    // or the old one marked as not known to restore, never a plain mark.
    let unread_broken = m.broken
        && m.old.is_some_and(|old| fingerprint(&to.join("nex")) == old)
        && !to.join("nex").join(wasp::backup::GOOD).exists();
    let now = site.db.position();
    if planted("running-left") && m.broken && unread {
        // A known limit, reported and not judged: a running mark beside an
        // old backup nobody read looks to wasp exactly like its own first
        // base cut short, so it can't tell to read it (see the plant).
        let pass = site.pass(dir);
        let mark = match read_good(&to) {
            None => "no finished mark",
            Some((_, true)) => "a finished mark noted as not known to be whole",
            Some((_, false)) => "a plain finished mark",
        };
        let secret = sealed.then(|| dir.join("gate.key"));
        let verify = match wasp::backup::verify(&to, secret.as_deref()) {
            Ok(_) => "--verify clean".to_owned(),
            Err(e) => format!(
                "--verify refuses: {}",
                e.chars().take(160).collect::<String>()
            ),
        };
        println!(
            "known limit (--plant running-left, the old backup that doesn't read): the next \
             pass {}, leaving {mark}; {verify}",
            if pass.finished { "finished" } else { "failed" }
        );
        outcome("known limit: a running mark over the old backup that doesn't read, reported only");
        return Ok(());
    }
    let mut pass = site.pass(dir);
    if no_room && unread {
        // With no room to read the old backup: the pass fails, says so,
        // moves nothing and marks nothing; never one finished on the old
        // backup unread. Then, with room, the next pass must end clean.
        if pass.finished && built_on_unread(&to, m) {
            return Err(
                "with no room to read the old backup, a pass finished on it unread".to_owned(),
            );
        }
        if !pass.finished {
            if to.join(wasp::backup::RUNNING).exists()
                || to.join("nex").join(wasp::backup::GOOD).exists()
                || to.join("nex").join(wasp::backup::ENDED).exists()
                || m.old.is_some_and(|old| fingerprint(&to.join("nex")) != old)
            {
                return Err(format!(
                    "with no room to read the old backup, a pass failed and left a mark or \
                     changed it: {:?}",
                    pass.made
                ));
            }
            let said = format!("{:?}", pass.made);
            if !said.contains("there is no room beside it for a copy of it") {
                return Err(format!(
                    "with no room to read the old backup, a pass failed without saying so: {said}"
                ));
            }
            outcome("with no room to read the old backup, the pass failed and moved nothing");
            std::fs::remove_file(dir.join("filler")).map_err(text)?;
            sync_dir(dir);
            first_read_left_now = first_read_left();
            pass = site.pass(dir);
        }
    }
    if planted("running-left") && unread && !pass.finished {
        // A state wasp no longer makes (see the plant): a pass may refuse
        // it, never mark the old backup good.
        if read_good(&to).is_some_and(|(_, noted)| !noted) {
            return Err(format!(
                "a pass that refused the old backup nobody read left a plain finished mark: {:?}",
                pass.made
            ));
        }
        outcome("a running mark left over an old backup nobody read: the next pass refused");
        return Ok(());
    }
    if first_read_left_now && !pass.finished {
        match &pass.made {
            Err(e) if e.contains("could not be read") => {}
            other => {
                return Err(format!(
                    "after the crash, the first read of the backup from before marks \
                     failed another way: {other:?}"
                ));
            }
        }
        pass = site.pass(dir);
    }
    if !pass.finished {
        return Err(format!(
            "after the crash, the next pass did not finish: {:?}; files: {:?}",
            pass.made, pass.blobs
        ));
    }
    let secret = sealed.then(|| dir.join("gate.key"));
    if let Err(e) = wasp::backup::verify(&to, secret.as_deref()) {
        let plain = read_good(&to).is_some_and(|(_, noted)| !noted);
        if unread_broken && !plain && to.join("nex").join("BACKUP").exists() {
            let scratch = scratch_dir();
            let r = restore_whole(&to, &scratch, secret.as_deref());
            let left = scratch.read_dir().is_ok_and(|mut d| d.next().is_some());
            let _ = std::fs::remove_dir_all(&scratch);
            return match r {
                Ok(said) => Err(format!(
                    "after the next pass, --verify refuses the old backup nobody could read \
                     ({e}), and a restore takes it: {said}"
                )),
                Err(_) if left => Err(
                    "after the next pass, a restore of the old backup nobody could read \
                     refused and left something in the new folder"
                        .to_owned(),
                ),
                Err(_) => {
                    outcome(
                        "after the crash, the next pass left the old backup nobody could read \
                         marked as not known to restore; --verify and a restore refuse it",
                    );
                    Ok(())
                }
            };
        }
        return Err(format!(
            "after the next pass, --verify refuses the folder: {e}{}",
            if plain && unread_broken {
                " (a plain finished mark on the old backup nobody read)"
            } else {
                ""
            }
        ));
    }
    let scratch = scratch_dir();
    let result = (|| {
        let said = restore_whole(&to, &scratch, secret.as_deref())
            .map_err(|e| format!("after the next pass, the folder does not restore: {e}"))?;
        if said.contains("not known to be whole") {
            return Err(format!(
                "after the next pass finished, a restore is not known to be whole: {said}"
            ));
        }
        let restored = Site::open(&scratch, sealed)
            .map_err(|e| format!("the restore after the next pass: {e}"))?;
        let opened = (|| {
            let at = restored.db.position();
            if at != now {
                return Err(format!(
                    "the next pass backed up commit {now}, and its restore went to {at}"
                ));
            }
            let held = restored
                .items()
                .map_err(|e| format!("restored after the next pass: {e}"))?;
            if held != *items {
                return Err(format!(
                    "the site holds items {items:?}, and the restore after the next pass {held:?}"
                ));
            }
            cleanup_clean(&restored)
        })();
        let closed = restored.close();
        opened?;
        closed
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

/// The position on the first line of the folder's finished mark, and
/// whether it is noted as not known to be whole.
fn read_good(to: &Path) -> Option<(u64, bool)> {
    let text = std::fs::read_to_string(to.join("nex").join(wasp::backup::GOOD)).ok()?;
    let mut lines = text.lines();
    let position = lines.next()?.trim().parse().ok()?;
    Some((position, lines.any(|l| l.trim() == "not known to be whole")))
}

/// `dry --plant`, before the first check, on a folder whose last pass
/// finished: `half-good` takes a base file out of the database backup,
/// marks the folder as running and writes a finished mark at its last
/// commit (a restore must refuse it); `missing-file` takes out a file of
/// an original (`--verify` must refuse the folder).
fn plant_in(dir: &Path, acked: &[Ack], sealed: bool, what: &str) -> Result<(), String> {
    if SECOND.load(Ordering::Relaxed) || dir.join("outage-check-ran").exists() {
        return Ok(());
    }
    #[cfg(not(feature = "earlier"))]
    if what == "upgrade-marked" {
        return upgrade::plant_marked(dir, acked);
    }
    let m = Model::of(acked);
    let Some((_, _, position)) = m.last_good() else {
        return Err("--plant needs a finished pass".to_owned());
    };
    let to = dir.join("backup");
    match what {
        "old-window" => {
            // A cut after the workload said it was taking pass 0's mark
            // away (and, after its next acknowledgement, the base file
            // out), with each removal on the disk: the check must accept
            // it. --from old|unreadable, --stop-after at that
            // acknowledgement.
            let Some(victim) = m.mark_try.clone().filter(|_| m.old.is_none()) else {
                return Err("--plant old-window needs a cut taking pass 0's mark away".to_owned());
            };
            let good = to.join("nex").join(wasp::backup::GOOD);
            if good.exists() {
                remove_synced(&good)?;
            }
            if let Some(victim) = victim.filter(|_| m.base_try) {
                break_old(&to.join("nex"), &victim)?;
            }
        }
        "reading-left" | "running-left" | "no-room" => {
            // With --from old (--stop-after 10 or 11) or --from unreadable
            // (--stop-after 11): pass 0's mark taken away (and the base
            // file out), as the workload said, so the old backup is one
            // nobody has read. Then a way the next pass might go on without
            // reading it: the folder a first read restores into left beside
            // it, as a stop while reading leaves it (reading-left); a
            // running mark left by a pass that went on without reading it
            // (running-left); or too little room on the file system for the
            // read (no-room, DIR on a small file system). A finished backup
            // nobody read must never look good: the check holds the next
            // pass to it.
            //
            // running-left makes a state wasp itself can't make: it writes a
            // running mark only over an old backup it has read and noted. A
            // rollback to a build without marks could leave it, and the roll
            // kit renames the running mark away for that. To wasp it looks
            // exactly like its own first base cut short, so it skips the
            // read there. Only in this plant may a restore of the old backup
            // that reads refuse it, naming it as cut short and leaving
            // nothing, and a pass refuse it; for the one that doesn't read,
            // what the next pass does is reported as a known limit, neither
            // a pass nor a failure. The crash jobs stay strict: one that
            // ever ends in a running mark, no finished mark and the old base
            // fails there. reading-left and no-room stay strict: with no
            // room, the restore still goes to pass 0, the pass fails moving
            // and marking nothing, and the pass after it, with room, ends
            // clean.
            unmark_old(&to, &m, what)?;
            match what {
                "reading-left" => {
                    let reading = to.join("nex.reading");
                    std::fs::create_dir_all(reading.join("log")).map_err(text)?;
                    write_synced(&reading.join("log").join("part"), "part of a read")?;
                }
                "running-left" => write_synced(&to.join(wasp::backup::RUNNING), "1\n")?,
                _ => leave_little_room(dir, &to)?,
            }
        }
        "log-gone" => {
            // With --from old, --stop-after 10: pass 0's mark taken away,
            // and the first log file of the content store's dump gone from
            // the old backup, as a trimmed one may be: nex-db restores it,
            // and the restored database doesn't open. Before any pass a
            // restore must refuse it, naming the damage, and leave
            // nothing; after the next passes a new base stands beside it,
            // set aside untouched, and --verify is clean.
            if m.old.is_some() || m.mark_try != Some(None) {
                return Err("--plant log-gone needs --from old --stop-after 10".to_owned());
            }
            // Trimmed: the database compacted (its log cut back to a
            // checkpoint), and its backup made anew from it in place of
            // pass 0's, holding the same items, with no marks.
            let site = Site::open(dir, sealed)?;
            let made = (|| {
                site.db.compact().map_err(text)?;
                let nex = to.join("nex");
                std::fs::remove_dir_all(&nex).map_err(text)?;
                site.db.backup(&nex).map_err(text)?;
                Ok::<(), String>(())
            })();
            site.close()?;
            made?;
            sync_dir(&to);
            unmark_old(&to, &m, what)?;
            remove_synced(
                &to.join("nex")
                    .join("base")
                    .join("content")
                    .join("store.dump")
                    .join("00000000000000000000.wal"),
            )?;
        }
        "aside-older" => {
            // With --from aside, after pass 1: the newest finished backup
            // gone, a new base cut short in its place, and only the older
            // copies set aside beside it (pass 0's): the check must fail.
            if from() != ASIDE {
                return Err("--plant aside-older needs --from aside".to_owned());
            }
            let nex = to.join("nex");
            std::fs::remove_dir_all(&nex).map_err(text)?;
            copy_dir_synced(&to.join("nex.100.old"), &nex)?;
            for mark in [wasp::backup::GOOD, wasp::backup::ENDED] {
                if nex.join(mark).exists() {
                    remove_synced(&nex.join(mark))?;
                }
            }
            write_synced(&to.join(wasp::backup::RUNNING), "100\n")?;
        }
        "aside-unreadable" => {
            // A new base cut short before any mark, and the only finished
            // copy beside it set aside as one a pass found damaged
            // (`nex.<time>.unreadable`), its log damaged in the middle with
            // whole records after, as a restore cutting a record a pass
            // was writing leaves it. Restore and --verify must refuse,
            // change nothing, and name that copy.
            let nex = to.join("nex");
            let old = to.join(UNREADABLE_ASIDE);
            if old.exists() {
                return Err(
                    "--plant aside-unreadable needs a start with no copy set aside (not --from aside)"
                        .to_owned(),
                );
            }
            std::fs::rename(&nex, &old).map_err(text)?;
            sync_dir(&to);
            copy_dir_synced(&old, &nex)?;
            for mark in [wasp::backup::GOOD, wasp::backup::ENDED] {
                if nex.join(mark).exists() {
                    remove_synced(&nex.join(mark))?;
                }
            }
            write_synced(&to.join(wasp::backup::RUNNING), "100\n")?;
            let seg = old.join("log").join("00000000000000000000.wal");
            let mut bytes = std::fs::read(&seg).map_err(text)?;
            let at = bytes.len() / 2;
            bytes[at..at + 64].fill(0);
            write_synced_bytes(&seg, &bytes)?;
        }
        "aside-cut" | "aside-no-good" | "aside-missing-file" => {
            // A new base cut short before any mark, with the finished copy
            // set aside beside it: `aside-cut` must pass; with that copy's
            // mark taken away, or one of its files, it must fail.
            let nex = to.join("nex");
            let old = to.join("nex.100.old");
            if old.exists() {
                return Err(format!(
                    "--plant {what} needs a start with no copy set aside (not --from aside)"
                ));
            }
            std::fs::rename(&nex, &old).map_err(text)?;
            sync_dir(&to);
            copy_dir_synced(&old, &nex)?;
            for mark in [wasp::backup::GOOD, wasp::backup::ENDED] {
                if nex.join(mark).exists() {
                    remove_synced(&nex.join(mark))?;
                }
            }
            write_synced(&to.join(wasp::backup::RUNNING), "100\n")?;
            if what == "aside-no-good" {
                remove_synced(&old.join(wasp::backup::GOOD))?;
            }
            if what == "aside-missing-file" {
                remove_synced(&old.join(victim_in(&old)?))?;
            }
        }
        "mark-lost" => {
            // Pass 0's mark gone in a cut before the workload said it was
            // taking it away: the check must fail it.
            if !matches!(from(), OLD | UNREADABLE) || m.mark_try.is_some() || m.old.is_some() {
                return Err(
                    "--plant mark-lost needs --from old|unreadable, cut after pass 0".to_owned(),
                );
            }
            remove_synced(&to.join("nex").join(wasp::backup::GOOD))?;
        }
        "blob-tmp" => {
            // What a copy into the backup cut short leaves: a file in the
            // copy's `tmp/`.
            let tmp = to.join("blobs").join("users.originals").join("tmp");
            std::fs::create_dir_all(&tmp).map_err(text)?;
            write_synced(&tmp.join("9c2418bc3981db0f8555ef51"), "part of a copy")?;
        }
        "restore-left" | "restore-torn-audit" => {
            // With --from restore, --stop-after at the restore's attempt: a
            // restore cut after it moved the audit file and the master
            // secret in, its own folder left with the database in it. The
            // check must accept it; with the audit file torn
            // (restore-torn-audit) it must fail.
            if !m.restore_try || m.restored {
                return Err(format!(
                    "--plant {what} needs --from restore cut at the restore's attempt"
                ));
            }
            let scratch = scratch_dir();
            let secret = sealed.then(|| dir.join("gate.key"));
            let made = (|| {
                restore_whole(&to, &scratch, secret.as_deref())?;
                let data = dir.join(RESTORED);
                copy_dir_synced(
                    &scratch.join("nex"),
                    &data.join("nex.restoring-1").join("nex"),
                )?;
                for (name, path) in entries(&scratch) {
                    if path.is_file() {
                        let mut bytes = std::fs::read(&path).map_err(text)?;
                        if what == "restore-torn-audit" && name == wasp::audit::FILE {
                            bytes.truncate(bytes.len() / 2);
                        }
                        // With the file's own mode: the master secret is
                        // owner-only, as wasp moves it in.
                        std::fs::write(data.join(&name), &bytes).map_err(text)?;
                        std::fs::set_permissions(
                            data.join(&name),
                            std::fs::metadata(&path).map_err(text)?.permissions(),
                        )
                        .map_err(text)?;
                    }
                }
                Ok::<(), String>(())
            })();
            let _ = std::fs::remove_dir_all(&scratch);
            made?;
        }
        "restore-no-key" | "restore-half-db" => {
            // With --from restore, after it returned: the master secret
            // gone from the new folder (sealed), or a file of its database
            // gone. The check must fail.
            if !m.restored {
                return Err(format!(
                    "--plant {what} needs --from restore run to its end"
                ));
            }
            let data = dir.join(RESTORED);
            if what == "restore-no-key" {
                remove_synced(&data.join("gate.key"))?;
            } else {
                let victim = files_under(&data.join("nex"))
                    .into_iter()
                    .max_by_key(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0))
                    .ok_or("the restored database holds no file")?;
                remove_synced(&victim)?;
            }
        }
        "half-good" => {
            let victim = files_under(&to.join("nex"))
                .into_iter()
                .filter(|p| {
                    let s = p.to_string_lossy().replace('\\', "/");
                    s.contains("/base/") && !s.contains(".dump/")
                })
                .max_by_key(|p| std::fs::metadata(p).map(|m| m.len()).unwrap_or(0))
                .ok_or("no base file to take out")?;
            remove_synced(&victim)?;
            write_synced(&to.join(wasp::backup::RUNNING), "1\n")?;
            write_synced(
                &to.join("nex").join(wasp::backup::GOOD),
                &format!("{position}\n"),
            )?;
        }
        _ => {
            let k = (0..ROUNDS * PER_ROUND)
                .filter(|k| item_kind(*k) == ItemKind::Original && m.made.contains(k))
                .min()
                .ok_or("no original made")?;
            let site = Site::open(dir, sealed)?;
            let record = site
                .originals
                .records()?
                .into_iter()
                .find(|r| r.key == key(k))
                .ok_or("the original's record is gone")?;
            let names = site.originals.copy_names(std::slice::from_ref(&record));
            site.close()?;
            let copies = to.join("blobs").join("users.originals");
            let mut gone = 0;
            for path in files_under(&copies) {
                let file = path.file_name().and_then(|n| n.to_str()).unwrap_or("");
                if names.iter().any(|n| n.to_string() == file) {
                    remove_synced(&path)?;
                    gone += 1;
                }
            }
            if gone == 0 {
                return Err(format!(
                    "the backup holds no file of original {k} ({names:?})"
                ));
            }
            println!(
                "planted: the backup's copy of original {} taken out",
                record.key
            );
        }
    }
    Ok(())
}

/// Whether `--plant what` was given (`dry` only).
fn planted(what: &str) -> bool {
    PLANT.lock().unwrap_or_else(|p| p.into_inner()).as_deref() == Some(what)
}

/// A pass finished building on the old backup nobody read: the folder's
/// backup has it in it, and no copy of it set aside holds it untouched.
fn built_on_unread(to: &Path, m: &Model) -> bool {
    let Some(old) = m.old else { return false };
    let kept_aside = entries(to).into_iter().any(|(name, path)| {
        name.starts_with("nex.")
            && (name.ends_with(".old") || name.ends_with(".unreadable"))
            && fingerprint(&path) == old
    });
    !kept_aside && to.join("nex").join("BACKUP").exists()
}

/// Takes pass 0's mark away, and with `--from unreadable` the base file,
/// as the workload said it would: the old backup as nobody has read it.
fn unmark_old(to: &Path, m: &Model, what: &str) -> Result<(), String> {
    let Some(victim) = m.mark_try.clone() else {
        return Err(format!(
            "--plant {what} needs --from old|unreadable cut after the workload said it was \
             taking pass 0's mark away"
        ));
    };
    if victim.is_some() && !m.base_try {
        return Err(format!(
            "--plant {what} with --from unreadable needs --stop-after 11"
        ));
    }
    let nex = to.join("nex");
    let good = nex.join(wasp::backup::GOOD);
    if good.exists() {
        remove_synced(&good)?;
    }
    if let Some(victim) = victim
        && nex.join(&victim).exists()
    {
        break_old(&nex, &victim)?;
    }
    Ok(())
}

/// Fills the file system `dir` is on until the room left is just over
/// what the old backup in `to` takes: less than the read of it needs (its
/// size and a tenth), more than the next pass's commits.
fn leave_little_room(dir: &Path, to: &Path) -> Result<(), String> {
    use std::io::Write;
    let size: u64 = files_under(&to.join("nex"))
        .iter()
        .filter_map(|p| std::fs::metadata(p).ok())
        .map(|m| m.len())
        .sum();
    let room =
        || -> Result<u64, String> { Ok(sys_lib::disk::space(dir).map_err(text)?.available.raw()) };
    let want = size + size / 25;
    let now = room()?;
    if now > 1 << 30 {
        return Err(format!(
            "--plant no-room needs DIR on a small file system (under 1 GiB free, not {now} \
             bytes)"
        ));
    }
    if now <= want {
        return Err(format!(
            "--plant no-room: the file system has {now} bytes free, and the backup takes {size}"
        ));
    }
    let mut filler = std::fs::File::create(dir.join("filler")).map_err(text)?;
    let chunk = vec![0x5Au8; 1 << 20];
    loop {
        let left = room()?;
        if left <= want {
            break;
        }
        let n = usize::try_from((left - want).min(chunk.len() as u64)).map_err(text)?;
        filler.write_all(&chunk[..n]).map_err(text)?;
        filler.sync_all().map_err(text)?;
    }
    let left = room()?;
    if left * 10 >= size * 11 {
        return Err(format!(
            "--plant no-room left {left} bytes free, enough to read a backup of {size}"
        ));
    }
    println!("planted: {left} bytes left free beside an old backup of {size} bytes");
    Ok(())
}

// ----- files -------------------------------------------------------------------

/// A new master secret in `path`, on the device before the workload
/// begins.
fn new_secret(path: &Path) -> Result<(), String> {
    let _ = wasp::secret::read_or_create(path)?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|f| f.sync_all())
        .map_err(text)?;
    if let Some(parent) = path.parent() {
        sync_dir(parent);
    }
    Ok(())
}

fn sync_dir(dir: &Path) {
    #[cfg(unix)]
    if let Ok(d) = std::fs::File::open(dir) {
        let _ = d.sync_all();
    }
    #[cfg(not(unix))]
    let _ = dir;
}

fn write_synced(path: &Path, text: &str) -> Result<(), String> {
    write_synced_bytes(path, text.as_bytes())
}

fn write_synced_bytes(path: &Path, bytes: &[u8]) -> Result<(), String> {
    use std::io::Write as _;
    let mut f = std::fs::File::create(path).map_err(|e| format!("{}: {e}", path.display()))?;
    f.write_all(bytes)
        .and_then(|()| f.sync_all())
        .map_err(|e| format!("{}: {e}", path.display()))?;
    if let Some(parent) = path.parent() {
        sync_dir(parent);
    }
    Ok(())
}

fn remove_synced(path: &Path) -> Result<(), String> {
    std::fs::remove_file(path).map_err(|e| format!("{}: {e}", path.display()))?;
    if let Some(parent) = path.parent() {
        sync_dir(parent);
    }
    Ok(())
}

/// Copies the folder `from` to `to`, every file and folder synced.
fn copy_dir_synced(from: &Path, to: &Path) -> Result<(), String> {
    std::fs::create_dir_all(to).map_err(|e| format!("{}: {e}", to.display()))?;
    for (name, path) in entries(from) {
        let into = to.join(&name);
        if path.is_dir() {
            copy_dir_synced(&path, &into)?;
        } else {
            std::fs::copy(&path, &into).map_err(|e| format!("{}: {e}", path.display()))?;
            std::fs::OpenOptions::new()
                .write(true)
                .open(&into)
                .and_then(|f| f.sync_all())
                .map_err(|e| format!("{}: {e}", into.display()))?;
        }
    }
    sync_dir(to);
    Ok(())
}

/// The entries of the folder `dir`, by name.
fn entries(dir: &Path) -> Vec<(String, PathBuf)> {
    let mut out: Vec<(String, PathBuf)> = std::fs::read_dir(dir)
        .map(|d| {
            d.flatten()
                .filter_map(|e| Some((e.file_name().into_string().ok()?, e.path())))
                .collect()
        })
        .unwrap_or_default();
    out.sort();
    out
}

/// The files under `dir`, sorted.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut files = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        for (_, path) in entries(&d) {
            if path.is_dir() {
                todo.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    files
}

/// What the files under `dir` hold, as one number: their paths and bytes.
/// Left out: a `nex.unsure` mark (wasp writes it into a backup just
/// before it puts that backup aside), nex-db's `LOCK` and `synced`
/// files, which a restore from a backup writes in it, and wasp's
/// `sync.probe` and `STOP-SKIPPED`, which a stop writes before it decides
/// whether to make a backup of its own.
fn fingerprint(dir: &Path) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for f in files_under(dir) {
        if f.file_name().is_some_and(|n| {
            n == wasp::backup::UNSURE
                || n == "LOCK"
                || n == "synced"
                || n == "sync.probe"
                || n == "STOP-SKIPPED"
        }) {
            continue;
        }
        f.strip_prefix(dir)
            .unwrap_or(&f)
            .to_string_lossy()
            .replace('\\', "/")
            .hash(&mut h);
        std::fs::read(&f).unwrap_or_default().hash(&mut h);
    }
    h.finish()
}

/// What each file under `dir` holds, by its path there.
fn file_prints(dir: &Path) -> BTreeMap<String, u64> {
    use std::hash::{Hash, Hasher};
    files_under(dir)
        .into_iter()
        .filter(|f| f.file_name().is_none_or(|n| n != "LOCK" && n != "synced"))
        .map(|f| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            std::fs::read(&f).unwrap_or_default().hash(&mut h);
            (
                f.strip_prefix(dir)
                    .unwrap_or(&f)
                    .to_string_lossy()
                    .replace('\\', "/"),
                h.finish(),
            )
        })
        .collect()
}

/// What each file under `dir` holds, by its path there, every file.
fn all_prints(dir: &Path) -> BTreeMap<String, u64> {
    use std::hash::{Hash, Hasher};
    files_under(dir)
        .into_iter()
        .map(|f| {
            let mut h = std::collections::hash_map::DefaultHasher::new();
            std::fs::read(&f).unwrap_or_default().hash(&mut h);
            (
                f.strip_prefix(dir)
                    .unwrap_or(&f)
                    .to_string_lossy()
                    .replace('\\', "/"),
                h.finish(),
            )
        })
        .collect()
}

/// A new folder off the device for a restore.
fn scratch_dir() -> PathBuf {
    let scratch = env::temp_dir().join(format!(
        "outage-wasp-backups-restore-{}-{}-{}",
        std::process::id(),
        SCRATCH.fetch_add(1, Ordering::Relaxed),
        SystemTime::now()
            .duration_since(SystemTime::UNIX_EPOCH)
            .map_or(0, |d| d.subsec_nanos())
    ));
    let _ = std::fs::remove_dir_all(&scratch);
    scratch
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}
