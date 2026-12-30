//! The stop, two ways.
//!
//! `--from stop`: passes 1 and 2 as before, then the site run as wasp runs
//! it (the database's close started first so it stops last, then the
//! backups, whose start pass is pass 3), two more rounds of items, and a
//! stop while the stop's own pass (pass 4) copies the new files. Each read
//! of a file in that pass is held until the stop's time for backups has
//! run out (`STOP_TIME - STOP_RESERVE - CLOSE_RESERVE`, read from wasp),
//! so the stop cuts the pass short at the next file, as it does a pass that
//! outlasts its time. On the kernel backend every write of the cut pass and
//! of the database's close is a crash point.
//!
//! `kill`: the same site in a child process, stopped the way a host stops
//! it: a SIGTERM, a second one a second later, and a SIGKILL 20 s after the
//! first if it is still running. A first stop runs to its end, and its
//! trace counts the writes after the SIGTERM; then one stop for each of
//! those writes (or a spread of them), each cut by a SIGKILL as soon as its
//! write is seen in the trace; and one stop whose pass hangs in a file read
//! until the 20 s SIGKILL lands in it. Every state a kill leaves goes through the
//! same check as a power cut's, with the acknowledgements the child wrote
//! as it went.
//!
//! `kill --from upgrade-stop`: the same stops, of the site `--from
//! upgrade-stop` runs: the first SIGTERM comes as soon as the first pass
//! after the upgrade has begun beside the start, so the kills fall in that
//! pass, in its database step as well as in its files, and in the close.
//! `kill --from upgrade-step`: no stop,
//! a SIGKILL at each write of `wasp db upgrade --reauthenticate` (or a
//! spread of them), and the same check as a power cut's after it.
//! `--first-only`: only the first stop, which runs to its end.
//! `--in-db-step`, `--after-stop CMD` and `--then-restart`: see the case's
//! README.

use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, AtomicU8, Ordering},
    },
    time::{Duration, Instant, SystemTime},
};

use outage::Acks;
use wasp::{
    backup::Blobs,
    blob::{BlobError, BlobUsage, LocalFiles, Name, Objects, Pending, ReadObjects, ReadSeek},
    originals::OriginalStores,
};
use wasp_core::suite::{Member, System};

use super::{Ack, STOP, Site, check, round, text};
#[cfg(not(feature = "earlier"))]
use super::{UPGRADE, UPGRADE_STOP};

/// The child runs as a host runs wasp: stopped by a signal.
static SIGNALS: AtomicBool = AtomicBool::new(false);

/// When the stop's pass may read a file: once the stop's time for backups
/// has run out.
static HOLD_UNTIL: Mutex<Option<Instant>> = Mutex::new(None);

/// In the child: the file the harness writes just before its SIGTERM.
static BEGAN: Mutex<Option<PathBuf>> = Mutex::new(None);

/// In the child: how far past the stop's time for backups a read of the
/// stop's pass is held (`--hang`: past the 20 s SIGKILL, a read that hangs).
static HOLD_PAST: Mutex<Duration> = Mutex::new(Duration::from_secs(1));

/// How far past the end of the stop's time for backups the `--hang` read is
/// held: past the 20 s SIGKILL.
const HANG: Duration = Duration::from_secs(16);

/// In the child: where each acknowledgement is written as it is pushed.
static ACK_LOG: Mutex<Option<fs::File>> = Mutex::new(None);

/// With `--from upgrade-stop`: a read of the running site's pass waits for
/// the stop, then is held as above.
static HOLD_FOR_STOP: AtomicBool = AtomicBool::new(false);

/// Whether a read of the running site's pass has reached [`hold`].
static READ_HELD: AtomicBool = AtomicBool::new(false);

/// In the child of `kill --from upgrade-step`: the step is marked in the
/// trace, its start and its end.
static STEP_MARKS: AtomicBool = AtomicBool::new(false);

/// What `kill` stops: the site of `--from stop`, of `--from upgrade-stop`,
/// or the upgrade step.
static KILL_MODE: AtomicU8 = AtomicU8::new(KILL_STOP);
const KILL_STOP: u8 = 0;
const KILL_UPGRADE_STOP: u8 = 1;
const KILL_UPGRADE_STEP: u8 = 2;
/// The next start on what the first stop left, and a second stop.
const KILL_RESTART_STOP: u8 = 3;
/// The same start's open of the database, cut by a SIGKILL at each write.
const KILL_RESTART_STEP: u8 = 4;

/// Whether the stops are of a step, with no SIGTERM: the upgrade step, or
/// the next start's open of the database.
fn stepping() -> bool {
    matches!(kill_mode(), KILL_UPGRADE_STEP | KILL_RESTART_STEP)
}

fn kill_mode() -> u8 {
    KILL_MODE.load(Ordering::Relaxed)
}

/// With `--in-db-step`: the first stop must come while the first pass
/// after the upgrade is still in its database step, or the run proves
/// nothing.
static WANT_DB_STEP: AtomicBool = AtomicBool::new(false);

/// A trace line that puts the old backup aside as
/// `nex.<time>.before-upgrade`, the end of the database step of the first
/// pass after an upgrade.
fn puts_aside(line: &str) -> bool {
    line.contains("rename") && line.contains(".before-upgrade\"")
}

/// Whether the stop came while the pass was still in its database step:
/// the old backup was not put aside before the first SIGTERM.
fn in_db_step(stop: &Stop) -> bool {
    !stop.aside_before_term
}

/// With `--after-stop CMD`: a shell command run once each stop has ended,
/// before what it left is checked (to take a slow disk's delay away, say).
static AFTER_STOP: Mutex<Option<String>> = Mutex::new(None);

/// With `--term-after MS`: the first SIGTERM comes that long after the site
/// is ready, to move the stop along the pass.
static TERM_AFTER: Mutex<Duration> = Mutex::new(Duration::ZERO);

/// With `--after-upgrade CMD`: a shell command the child runs once the
/// upgrade step has ended, before the site opens (to slow a disk from
/// there on, say).
static AFTER_UPGRADE: Mutex<Option<String>> = Mutex::new(None);

/// In the child: runs the `--after-upgrade` command, if there is one.
pub(super) fn after_upgrade() -> Result<(), String> {
    let cmd = AFTER_UPGRADE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    if let Some(cmd) = cmd {
        let ran = Command::new("sh").arg("-c").arg(&cmd).status();
        if !ran.is_ok_and(|s| s.success()) {
            return Err(format!("--after-upgrade {cmd:?} failed"));
        }
    }
    Ok(())
}

/// Whether the first stop made no pass of its own, and the restore's age
/// it left, for the next start's check.
static FIRST_MADE_NONE: AtomicBool = AtomicBool::new(false);
static FIRST_AGE: Mutex<Option<u64>> = Mutex::new(None);

/// A `name=value` number in a stop's result line.
fn result_field(result: &str, name: &str) -> Option<u64> {
    result
        .split_whitespace()
        .find_map(|r| r.strip_prefix(name)?.strip_prefix('=')?.parse().ok())
}

/// From a site's log: how long it took to come up and how long its
/// database's close took, for the record.
fn times(log: &str) -> String {
    let num_after = |key: &str| -> Option<u64> {
        let at = log.find(key)? + key.len();
        log[at..]
            .chars()
            .take_while(char::is_ascii_digit)
            .collect::<String>()
            .parse()
            .ok()
    };
    let mut out = String::new();
    if let Some(ms) = num_after("\"boot_ms\":") {
        out.push_str(&format!("; came up in {ms} ms"));
    }
    if let Some(ms) = num_after("the database closed cleanly (") {
        out.push_str(&format!("; the database's close took {ms} ms"));
    }
    out
}

/// Whether a copy set aside in the backup folder `backup` (`nex.<time>.old`)
/// holds a finished mark at `position`.
fn old_copy_at(backup: &Path, position: u64) -> bool {
    fs::read_dir(backup).into_iter().flatten().flatten().any(|e| {
        let name = e.file_name().to_string_lossy().into_owned();
        name.starts_with("nex.")
            && name.ends_with(".old")
            && fs::read_to_string(e.path().join(wasp::backup::GOOD))
                .ok()
                .and_then(|t| t.lines().next()?.trim().parse::<u64>().ok())
                == Some(position)
    })
}

/// The count in the backup folder's STOP-SKIPPED: stops in a row that made
/// no backup of their own. None when the file isn't there.
fn stops_skipped(dir: &Path) -> Option<u64> {
    fs::read_to_string(dir.join("backup").join("STOP-SKIPPED"))
        .ok()
        .and_then(|t| t.trim().parse().ok())
}

/// Whether the first stop left the database closed, for the next start.
static LEFT_CLOSED: AtomicBool = AtomicBool::new(false);

/// The Passenger shim's SIGKILL after its SIGTERM.
const SHIM_KILL: Duration = Duration::from_secs(20);

/// The most a child is waited for before the test gives up, saying it
/// proves nothing.
const FAILSAFE: Duration = Duration::from_secs(900);

/// How long after the stop's first signal a pass may still copy files.
fn backups_end() -> Duration {
    wasp::STOP_TIME - wasp::STOP_RESERVE - wasp::CLOSE_RESERVE
}

/// Holds a read of the stop's pass until the stop's time for backups has
/// run out (and a second more). Before the stop, nothing is held, but with
/// [`HOLD_FOR_STOP`] the read waits for the stop.
fn hold() {
    READ_HELD.store(true, Ordering::Relaxed);
    let waiting = Instant::now();
    loop {
        let held = hold_once();
        if held || !HOLD_FOR_STOP.load(Ordering::Relaxed) || waiting.elapsed() > FAILSAFE {
            return;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// [`hold`] once the stop's time is known: whether it was.
fn hold_once() -> bool {
    let mut until = *HOLD_UNTIL.lock().unwrap_or_else(|p| p.into_inner());
    if until.is_none() {
        let began = BEGAN.lock().unwrap_or_else(|p| p.into_inner()).clone();
        if let Some(at) = began
            .and_then(|b| fs::metadata(b).ok())
            .and_then(|m| m.modified().ok())
        {
            let past = *HOLD_PAST.lock().unwrap_or_else(|p| p.into_inner());
            let end = at + backups_end() + past;
            let left = end
                .duration_since(SystemTime::now())
                .unwrap_or(Duration::ZERO);
            until = Some(Instant::now() + left);
            *HOLD_UNTIL.lock().unwrap_or_else(|p| p.into_inner()) = until;
        }
    }
    let Some(until) = until else {
        return false;
    };
    let now = Instant::now();
    if until > now {
        std::thread::sleep(until - now);
    }
    true
}

/// The site's files as the running site's backups read them, each read
/// held by [`hold`].
struct Held(Arc<LocalFiles>);

impl ReadObjects for Held {
    fn open(&self, name: &Name) -> Result<Option<Box<dyn ReadSeek>>, BlobError> {
        hold();
        ReadObjects::open(&*self.0, name)
    }

    fn size(&self, name: &Name) -> Result<Option<u64>, BlobError> {
        ReadObjects::size(&*self.0, name)
    }

    fn touched(&self, name: &Name) -> Result<Option<SystemTime>, BlobError> {
        ReadObjects::touched(&*self.0, name)
    }

    fn list(&self) -> Result<Vec<Name>, BlobError> {
        ReadObjects::list(&*self.0)
    }

    fn usage(&self) -> Result<BlobUsage, BlobError> {
        ReadObjects::usage(&*self.0)
    }

    fn sealed(&self) -> Result<bool, BlobError> {
        ReadObjects::sealed(&*self.0)
    }
}

impl Objects for Held {
    fn create(&self) -> Result<Box<dyn Pending>, BlobError> {
        Objects::create(&*self.0)
    }

    fn touch(&self, name: &Name) -> Result<bool, BlobError> {
        Objects::touch(&*self.0, name)
    }

    fn delete(&self, name: &Name) -> Result<(), BlobError> {
        Objects::delete(&*self.0, name)
    }

    fn remove_untouched(&self, name: &Name, cutoff: SystemTime) -> Result<bool, BlobError> {
        Objects::remove_untouched(&*self.0, name, cutoff)
    }

    fn set_sealed(&self, sealed: bool) -> Result<(), BlobError> {
        Objects::set_sealed(&*self.0, sealed)
    }
}

/// A backup field of the status.
fn field(name: &str) -> u64 {
    wasp::backup::status_fields()
        .into_iter()
        .find(|(k, _)| *k == name)
        .map_or(0, |(_, v)| v)
}

/// After passes 1 and 2: the site run as wasp runs it, two rounds of items,
/// and the stop, which cuts its own pass short and closes the database.
pub(super) fn run_and_stop(
    site: Site,
    dir: &Path,
    acks: &mut Acks<Ack>,
    mut made: usize,
) -> Result<(), String> {
    let signals = SIGNALS.load(Ordering::Relaxed);
    let to = dir.join("backup");
    wasp::status::began(dir);
    let root = std::env::temp_dir().join(format!("outage-wasp-stop-root-{}", std::process::id()));
    let builder = System::builder("wasp-backups-case")
        .portable(root.clone())
        .single_instance(false)
        .shutdown_deadline(wasp::STOP_TIME)
        .member_reserve(wasp::STOP_RESERVE);
    let builder = if signals {
        builder
    } else {
        builder
            .process_wide(false)
            .crash_capture(false)
            .disable(Member::Signals)
    };
    let mut boot = builder
        .boot()
        .map_err(|e| format!("the site does not boot: {e}"))?;
    let closer = wasp::close::CloseAtStop::new(Some(site.db.clone()));
    let state = closer.state();
    boot.start(closer)
        .map_err(|e| format!("the database's close does not start: {e}"))?;
    let stores: OriginalStores = Arc::new(Mutex::new(vec![(
        "users".to_owned(),
        site.originals.clone(),
    )]));
    let files: Arc<dyn Objects> = Arc::new(Held(site.files.clone()));
    let blobs: Blobs = vec![("users.originals".to_owned(), files)];
    let settings = wasp::backup::BackupSettings {
        path: to.clone(),
        every: Duration::from_secs(3600),
        prune_after_start: Duration::from_secs(2 * 3600),
    };
    super::push(
        acks,
        Ack::PassTry {
            n: 3,
            items: made,
            position: site.db.position(),
        },
    )?;
    boot.start(
        wasp::backup::Backups::new(settings, site.db.clone())
            .with_audit(Some(dir.to_path_buf()))
            .with_blobs(blobs)
            .with_originals(stores),
    )
    .map_err(|e| format!("the backups do not start: {e}"))?;
    if to.join(wasp::backup::RUNNING).exists() {
        return Err("the start pass did not finish".to_owned());
    }
    super::push(
        acks,
        Ack::Pass {
            n: 3,
            finished: true,
        },
    )?;
    let system = boot
        .ready()
        .map_err(|e| format!("the site is not ready: {e}"))?;
    round(&site, dir, acks, &mut made)?;
    round(&site, dir, acks, &mut made)?;
    let position = site.db.position();
    // The site's own handles go: from here only the running site's
    // subsystems hold the database, as in wasp.
    drop(site);
    super::push(
        acks,
        Ack::PassTry {
            n: 4,
            items: made,
            position,
        },
    )?;
    let began = Instant::now();
    let mut site_exit_ok = true;
    if signals {
        fs::write(
            with_suffix(dir, "ready"),
            format!("{}\n", std::process::id()),
        )
        .map_err(text)?;
        site_exit_ok = system.run() == std::process::ExitCode::SUCCESS;
    } else {
        *HOLD_UNTIL.lock().unwrap_or_else(|p| p.into_inner()) =
            Some(Instant::now() + backups_end() + Duration::from_secs(1));
        let _ = system.shutdown();
    }
    let took = began.elapsed();
    state.after_run();
    let _ = fs::remove_dir_all(&root);
    let running = to.join(wasp::backup::RUNNING).exists();
    let (failures, cut_short) = (field("backup_failures"), field("backup_restore_cut_short"));
    let stop_skipped = field("backup_stop_skipped");
    let age = field("backup_restore_age_s");
    let closed = state.closed_in_the_stop();
    if signals {
        fs::write(
            with_suffix(dir, "result"),
            format!(
                "closed_in_the_stop={closed} running={running} backup_failures={failures} \
                 backup_restore_cut_short={cut_short} site_exit_ok={site_exit_ok} \
                 backup_stop_skipped={stop_skipped} \
                 backup_restore_age_s={age}\n"
            ),
        )
        .map_err(text)?;
    } else {
        let mut wrong = Vec::new();
        if !running {
            wrong.push("the stop's pass was not cut short: its running mark is gone");
        }
        if failures != 0 {
            wrong.push("the pass the stop cut short counts as a failure");
        }
        if cut_short != 1 {
            wrong.push("the status does not say a restore goes back past a pass cut short");
        }
        if !closed {
            wrong.push("the database did not close in the stop");
        }
        if took >= wasp::STOP_TIME {
            wrong.push("the stop outlasted its time");
        }
        if !wrong.is_empty() {
            return Err(format!(
                "the stop ({} ms): {}; backup_failures={failures}, \
                 backup_restore_cut_short={cut_short}",
                took.as_millis(),
                wrong.join("; ")
            ));
        }
    }
    super::push(
        acks,
        Ack::Pass {
            n: 4,
            finished: false,
        },
    )?;
    super::push(acks, Ack::Closed)
}

/// `--from upgrade-stop`, after the upgrade step: the site run as wasp
/// runs it, its first pass after the upgrade (pass 1) beside the start, and
/// the stop while that pass is still running. Without signals the stop
/// comes once the pass has made its database step and reached its files,
/// which are held until the stop's time for backups runs out, so the stop
/// cuts it short; in the child of `kill` it comes as soon as the pass has
/// begun.
#[cfg(not(feature = "earlier"))]
pub(super) fn run_after_upgrade(
    site: Site,
    dir: &Path,
    acks: &mut Acks<Ack>,
    made: usize,
) -> Result<(), String> {
    let signals = SIGNALS.load(Ordering::Relaxed);
    let to = dir.join("backup");
    // Before anything boots: a dry run stopped here leaves nothing running.
    super::push(
        acks,
        Ack::PassTry {
            n: 1,
            items: made,
            position: site.db.position(),
        },
    )?;
    HOLD_FOR_STOP.store(true, Ordering::Relaxed);
    READ_HELD.store(false, Ordering::Relaxed);
    *HOLD_UNTIL.lock().unwrap_or_else(|p| p.into_inner()) = None;
    wasp::status::began(dir);
    let root = std::env::temp_dir().join(format!(
        "outage-wasp-upgrade-stop-root-{}",
        std::process::id()
    ));
    let builder = System::builder("wasp-backups-case")
        .portable(root.clone())
        .single_instance(false)
        .shutdown_deadline(wasp::STOP_TIME)
        .member_reserve(wasp::STOP_RESERVE);
    let builder = if signals {
        builder
    } else {
        builder
            .process_wide(false)
            .crash_capture(false)
            .disable(Member::Signals)
    };
    let mut boot = builder
        .boot()
        .map_err(|e| format!("the site does not boot: {e}"))?;
    let closer = wasp::close::CloseAtStop::new(Some(site.db.clone()));
    let state = closer.state();
    boot.start(closer)
        .map_err(|e| format!("the database's close does not start: {e}"))?;
    let stores: OriginalStores = Arc::new(Mutex::new(vec![(
        "users".to_owned(),
        site.originals.clone(),
    )]));
    let files: Arc<dyn Objects> = Arc::new(Held(site.files.clone()));
    let blobs: Blobs = vec![("users.originals".to_owned(), files)];
    let settings = wasp::backup::BackupSettings {
        path: to.clone(),
        every: Duration::from_secs(3600),
        prune_after_start: Duration::from_secs(2 * 3600),
    };
    boot.start(
        wasp::backup::Backups::new(settings, site.db.clone())
            .with_audit(Some(dir.to_path_buf()))
            .with_blobs(blobs)
            .with_originals(stores),
    )
    .map_err(|e| format!("the backups do not start: {e}"))?;
    if READ_HELD.load(Ordering::Relaxed) && !to.join(wasp::backup::RUNNING).exists() {
        return Err("the first pass after the upgrade ran in the start, not beside it".to_owned());
    }
    let system = boot
        .ready()
        .map_err(|e| format!("the site is not ready: {e}"))?;
    // From here only the running site's subsystems hold the database.
    drop(site);
    let began = Instant::now();
    let mut site_exit_ok = true;
    if signals {
        fs::write(
            with_suffix(dir, "ready"),
            format!("{}\n", std::process::id()),
        )
        .map_err(text)?;
        site_exit_ok = system.run() == std::process::ExitCode::SUCCESS;
    } else {
        let waiting = Instant::now();
        while !READ_HELD.load(Ordering::Relaxed) {
            if waiting.elapsed() > FAILSAFE {
                let _ = system.shutdown();
                return Err("the first pass after the upgrade never reached its files".to_owned());
            }
            std::thread::sleep(Duration::from_millis(5));
        }
        *HOLD_UNTIL.lock().unwrap_or_else(|p| p.into_inner()) =
            Some(Instant::now() + backups_end() + Duration::from_secs(1));
        let _ = system.shutdown();
    }
    let took = began.elapsed();
    state.after_run();
    let _ = fs::remove_dir_all(&root);
    let running = to.join(wasp::backup::RUNNING).exists();
    let (failures, cut_short) = (field("backup_failures"), field("backup_restore_cut_short"));
    let stop_skipped = field("backup_stop_skipped");
    let age = field("backup_restore_age_s");
    let closed = state.closed_in_the_stop();
    if signals {
        fs::write(
            with_suffix(dir, "result"),
            format!(
                "closed_in_the_stop={closed} running={running} backup_failures={failures} \
                 backup_restore_cut_short={cut_short} site_exit_ok={site_exit_ok} \
                 backup_stop_skipped={stop_skipped} \
                 backup_restore_age_s={age}\n"
            ),
        )
        .map_err(text)?;
    } else {
        let mut wrong = Vec::new();
        if !running {
            wrong.push(
                "the stop did not cut the first pass after the upgrade short: its running mark \
                 is gone",
            );
        }
        if failures != 0 {
            wrong.push("the pass the stop cut short counts as a failure");
        }
        if !closed {
            wrong.push("the database did not close in the stop");
        }
        if took >= wasp::STOP_TIME {
            wrong.push("the stop outlasted its time");
        }
        if !wrong.is_empty() {
            return Err(format!(
                "the stop in the first pass after the upgrade ({} ms): {}; backup_failures={failures}",
                took.as_millis(),
                wrong.join("; ")
            ));
        }
    }
    super::push(
        acks,
        Ack::Pass {
            n: 1,
            finished: false,
        },
    )?;
    super::push(acks, Ack::Closed)
}

/// In the child of `kill --from upgrade-step`, just before the upgrade
/// step: says the child is ready, waits for the harness, and marks the
/// step's start in the trace. Elsewhere nothing.
pub(super) fn step_begins(dir: &Path) -> Result<(), String> {
    if !STEP_MARKS.load(Ordering::Relaxed) {
        return Ok(());
    }
    fs::write(
        with_suffix(dir, "ready"),
        format!("{}\n", std::process::id()),
    )
    .map_err(text)?;
    let waiting = Instant::now();
    while !with_suffix(dir, "began").exists() {
        if waiting.elapsed() > FAILSAFE {
            return Err("the harness never began".to_owned());
        }
        std::thread::sleep(Duration::from_millis(5));
    }
    fs::create_dir(with_suffix(dir, "step-begins")).map_err(text)
}

/// The step's end, marked in the trace the same way.
pub(super) fn step_ends(dir: &Path) -> Result<(), String> {
    if !STEP_MARKS.load(Ordering::Relaxed) {
        return Ok(());
    }
    fs::create_dir(with_suffix(dir, "step-ends")).map_err(text)
}

/// `DIR.<what>`, beside the site's folder.
fn with_suffix(dir: &Path, what: &str) -> PathBuf {
    let mut name = dir.as_os_str().to_owned();
    name.push(".");
    name.push(what);
    PathBuf::from(name)
}

// ----- acknowledgements written as they are pushed ------------------------------

/// Writes `ack` to the child's acknowledgement file, if there is one.
pub(super) fn log_ack(ack: &Ack) {
    let mut slot = ACK_LOG.lock().unwrap_or_else(|p| p.into_inner());
    let Some(file) = slot.as_mut() else {
        return;
    };
    let line = match ack {
        Ack::Ready => "ready".to_owned(),
        Ack::ItemTry(k) => format!("item-try {k}"),
        Ack::Item(k) => format!("item {k}"),
        Ack::PassTry { n, items, position } => format!("pass-try {n} {items} {position}"),
        Ack::Pass { n, finished } => format!("pass {n} {}", u8::from(*finished)),
        Ack::Closed => "closed".to_owned(),
        Ack::EarlierTry => "earlier-try".to_owned(),
        Ack::Earlier { prints } => {
            let mut line = "earlier".to_owned();
            for (file, print) in prints {
                line.push_str(&format!(" {file}={print}"));
            }
            line
        }
        Ack::UpgradeTry => "upgrade-try".to_owned(),
        Ack::Upgraded => "upgraded".to_owned(),
        other => format!("other {other:?}"),
    };
    let _ = writeln!(file, "{line}");
}

fn parse_acks(text: &str) -> Result<Vec<Ack>, String> {
    let mut acks = Vec::new();
    for line in text.lines() {
        let words: Vec<&str> = line.split(' ').collect();
        let num = |i: usize| -> Result<u64, String> {
            words
                .get(i)
                .and_then(|w| w.parse().ok())
                .ok_or(format!("an acknowledgement that does not read: {line}"))
        };
        acks.push(match words[0] {
            "ready" => Ack::Ready,
            "item-try" => Ack::ItemTry(num(1)? as usize),
            "item" => Ack::Item(num(1)? as usize),
            "pass-try" => Ack::PassTry {
                n: num(1)? as u32,
                items: num(2)? as usize,
                position: num(3)?,
            },
            "pass" => Ack::Pass {
                n: num(1)? as u32,
                finished: num(2)? == 1,
            },
            "closed" => Ack::Closed,
            "earlier-try" => Ack::EarlierTry,
            "earlier" => {
                let mut prints = std::collections::BTreeMap::new();
                for word in &words[1..] {
                    let (file, print) = word
                        .rsplit_once('=')
                        .and_then(|(f, p)| Some((f.to_owned(), p.parse::<u64>().ok()?)))
                        .ok_or(format!("an acknowledgement that does not read: {line}"))?;
                    prints.insert(file, print);
                }
                Ack::Earlier { prints }
            }
            "upgrade-try" => Ack::UpgradeTry,
            "upgraded" => Ack::Upgraded,
            _ => return Err(format!("an acknowledgement that does not read: {line}")),
        });
    }
    Ok(acks)
}

// ----- the child ----------------------------------------------------------------

/// `kill-site DIR [--sealed] [--hang]`: the site, stopped by a signal. Each
/// acknowledgement goes to `DIR.acks` as it is pushed; `DIR.ready` holds
/// the process id once the stop may come; `DIR.result` says how the stop
/// ended, if it did.
pub(super) fn site(args: &[String]) -> Result<(), String> {
    let dir = PathBuf::from(args.first().ok_or("kill-site DIR [--sealed]")?);
    let sealed = args.iter().any(|a| a == "--sealed");
    if let Some(i) = args.iter().position(|a| a == "--restart") {
        SIGNALS.store(true, Ordering::Relaxed);
        return restart(&dir, sealed, args.get(i + 1).map(String::as_str));
    }
    if args.iter().any(|a| a == "--hang") {
        *HOLD_PAST.lock().unwrap_or_else(|p| p.into_inner()) = HANG;
    }
    let after = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1))
            .cloned()
    };
    if let Some(exe) = after("--earlier") {
        super::set_earlier(&exe);
    }
    if let Some(cmd) = after("--after-upgrade") {
        *AFTER_UPGRADE.lock().unwrap_or_else(|p| p.into_inner()) = Some(cmd);
    }
    match after("--from").as_deref() {
        None | Some("stop") => super::FROM.store(STOP, Ordering::Relaxed),
        #[cfg(not(feature = "earlier"))]
        Some("upgrade-stop") => super::FROM.store(UPGRADE_STOP, Ordering::Relaxed),
        #[cfg(not(feature = "earlier"))]
        Some("upgrade-step") => {
            super::FROM.store(UPGRADE, Ordering::Relaxed);
            STEP_MARKS.store(true, Ordering::Relaxed);
        }
        Some(other) => return Err(format!("kill-site --from {other}: not a start it runs")),
    }
    SIGNALS.store(true, Ordering::Relaxed);
    *BEGAN.lock().unwrap_or_else(|p| p.into_inner()) = Some(with_suffix(&dir, "began"));
    *ACK_LOG.lock().unwrap_or_else(|p| p.into_inner()) =
        Some(fs::File::create(with_suffix(&dir, "acks")).map_err(text)?);
    outage::dry_run(
        &dir,
        |dir: &Path, acks: &mut Acks<Ack>| super::run_workload(dir, acks, sealed),
        |_: &Path, _: &[Ack]| Ok::<(), String>(()),
    )
    .map(|_| ())
    .map_err(text)
}

/// In the child: the next start on what a stop left (the harness copied it
/// here with its acknowledgements, and the start adds none). `step`: the
/// database's open, marked in the trace, then its close. `stop`: the site
/// as wasp runs it, until the harness stops it.
fn restart(dir: &Path, sealed: bool, how: Option<&str>) -> Result<(), String> {
    match how {
        Some("step") => {
            STEP_MARKS.store(true, Ordering::Relaxed);
            step_begins(dir)?;
            let site = Site::open(dir, sealed)?;
            step_ends(dir)?;
            site.close()
        }
        Some("stop") => {
            let site = Site::open(dir, sealed)?;
            let to = dir.join("backup");
            wasp::status::began(dir);
            let root = std::env::temp_dir()
                .join(format!("outage-wasp-restart-root-{}", std::process::id()));
            let mut boot = System::builder("wasp-backups-case")
                .portable(root.clone())
                .single_instance(false)
                .shutdown_deadline(wasp::STOP_TIME)
                .member_reserve(wasp::STOP_RESERVE)
                .boot()
                .map_err(|e| format!("the site does not boot: {e}"))?;
            let closer = wasp::close::CloseAtStop::new(Some(site.db.clone()));
            let state = closer.state();
            boot.start(closer)
                .map_err(|e| format!("the database's close does not start: {e}"))?;
            let stores: OriginalStores = Arc::new(Mutex::new(vec![(
                "users".to_owned(),
                site.originals.clone(),
            )]));
            let files: Arc<dyn Objects> = site.files.clone();
            let blobs: Blobs = vec![("users.originals".to_owned(), files)];
            let settings = wasp::backup::BackupSettings {
                path: to.clone(),
                every: Duration::from_secs(3600),
                prune_after_start: Duration::from_secs(2 * 3600),
            };
            boot.start(
                wasp::backup::Backups::new(settings, site.db.clone())
                    .with_audit(Some(dir.to_path_buf()))
                    .with_blobs(blobs)
                    .with_originals(stores),
            )
            .map_err(|e| format!("the backups do not start: {e}"))?;
            let system = boot
                .ready()
                .map_err(|e| format!("the site is not ready: {e}"))?;
            drop(site);
            fs::write(
                with_suffix(dir, "ready"),
                format!("{}\n", std::process::id()),
            )
            .map_err(text)?;
            let site_exit_ok = system.run() == std::process::ExitCode::SUCCESS;
            state.after_run();
            let _ = fs::remove_dir_all(&root);
            let running = to.join(wasp::backup::RUNNING).exists();
            let (failures, cut_short) =
                (field("backup_failures"), field("backup_restore_cut_short"));
            let stop_skipped = field("backup_stop_skipped");
            let age = field("backup_restore_age_s");
            fs::write(
                with_suffix(dir, "result"),
                format!(
                    "closed_in_the_stop={} running={running} backup_failures={failures} \
                     backup_restore_cut_short={cut_short} site_exit_ok={site_exit_ok} \
                 backup_stop_skipped={stop_skipped} \
                 backup_restore_age_s={age}\n",
                    state.closed_in_the_stop()
                ),
            )
            .map_err(text)
        }
        _ => Err("kill-site --restart step|stop".to_owned()),
    }
}

// ----- the harness ----------------------------------------------------------------

/// How one stop went wrong.
enum Failed {
    /// wasp's: the state or the stop is not as it must be.
    Wasp(String),
    /// The test's: a wait ran past the failsafe, which proves nothing.
    Nothing(String),
}

/// What one stop did.
struct Stop {
    /// The writes seen in the trace after the first SIGTERM.
    writes: Vec<String>,
    /// The write the SIGKILL was sent at, when one was.
    killed_at: Option<String>,
    /// From the first SIGTERM to the end of the process.
    took: Duration,
    /// Whether the old backup was put aside before the first SIGTERM.
    aside_before_term: bool,
    /// The site's exit code, if it ended with one.
    exit: Option<i32>,
    /// What the backup folder held just before the first SIGTERM.
    backup_before_term: Option<u64>,
    /// The count in the folder's STOP-SKIPPED just before the first SIGTERM.
    skipped_before_term: Option<u64>,
}

fn signal(name: &str, pid: &str) {
    let _ = Command::new("kill")
        .arg(format!("-{name}"))
        .arg(pid)
        .stderr(Stdio::null())
        .status();
}

/// A line of an `strace -f -ttt` log without its process id and time.
fn call_of(line: &str) -> &str {
    let rest = line.split_once(' ').map_or(line, |(_, r)| r).trim_start();
    match rest.split_once(' ') {
        Some((t, r)) if !t.is_empty() && t.chars().all(|c| c.is_ascii_digit() || c == '.') => {
            r.trim_start()
        }
        _ => rest,
    }
}

/// A line of an `strace -f` log that begins a system call, not one that
/// resumes it or says a signal or an exit.
fn begins_call(line: &str) -> bool {
    let rest = call_of(line);
    rest.chars().next().is_some_and(|c| c.is_ascii_lowercase()) && rest.contains('(')
}

/// One stop of a fresh site in `dir`: SIGTERM, a second one a second later,
/// and, with `kill_at`, a SIGKILL once that many writes are seen after the
/// first; without, a SIGKILL only at 20 s.
fn one_stop(
    dir: &Path,
    sealed: bool,
    kill_at: Option<usize>,
    hang: bool,
    from: Option<&Path>,
) -> Result<Stop, Failed> {
    let wasp = Failed::Wasp;
    for what in ["acks", "ready", "began", "result", "strace", "stderr"] {
        let _ = fs::remove_file(with_suffix(dir, what));
    }
    for what in ["step-begins", "step-ends"] {
        let _ = fs::remove_dir(with_suffix(dir, what));
    }
    let _ = fs::remove_dir_all(dir);
    // The next start runs on a copy of what the first stop left.
    if let Some(left) = from {
        copy_left(left, dir).map_err(Failed::Nothing)?;
    }
    let step = stepping();
    let me = std::env::current_exe().map_err(|e| wasp(text(e)))?;
    let trace = with_suffix(dir, "strace");
    let stderr = fs::File::create(with_suffix(dir, "stderr")).map_err(|e| wasp(text(e)))?;
    let mut cmd = Command::new("strace");
    cmd.arg("-f")
        .arg("-qq")
        .arg("-ttt")
        .arg("-o")
        .arg(&trace)
        .arg("-e")
        .arg(
            "trace=write,writev,pwrite64,pwritev,pwritev2,fsync,fdatasync,sync_file_range,\
             rename,renameat,renameat2,unlink,unlinkat,ftruncate,mkdir,mkdirat,rmdir",
        )
        .arg(&me)
        .arg("kill-site")
        .arg(dir);
    if sealed {
        cmd.arg("--sealed");
    }
    if hang {
        cmd.arg("--hang");
    }
    match kill_mode() {
        KILL_UPGRADE_STOP => {
            cmd.arg("--from").arg("upgrade-stop");
        }
        KILL_UPGRADE_STEP => {
            cmd.arg("--from").arg("upgrade-step");
        }
        KILL_RESTART_STOP => {
            cmd.arg("--restart").arg("stop");
        }
        KILL_RESTART_STEP => {
            cmd.arg("--restart").arg("step");
        }
        _ => {}
    }
    if let Some(exe) = super::EARLIER
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
    {
        cmd.arg("--earlier").arg(exe);
    }
    // Only the first stop's child runs the upgrade step from the start.
    let after = AFTER_UPGRADE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone();
    if let Some(after) = after.filter(|_| from.is_none()) {
        cmd.arg("--after-upgrade").arg(after);
    }
    cmd.stdout(Stdio::null()).stderr(stderr);
    let mut child = cmd.spawn().map_err(|e| {
        wasp(format!(
            "strace could not be started (is it installed?): {e}"
        ))
    })?;
    let ready = with_suffix(dir, "ready");
    let waiting = Instant::now();
    let pid = loop {
        if let Ok(pid) = fs::read_to_string(&ready)
            && pid.ends_with('\n')
        {
            break pid.trim().to_owned();
        }
        if let Ok(Some(status)) = child.try_wait() {
            let said = fs::read_to_string(with_suffix(dir, "stderr")).unwrap_or_default();
            return Err(wasp(format!(
                "the site ended ({status}) before it was ready: {}",
                said.trim()
            )));
        }
        if waiting.elapsed() > FAILSAFE {
            let _ = child.kill();
            return Err(Failed::Nothing("the site was never ready".to_owned()));
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    fs::write(with_suffix(dir, "began"), b"").map_err(|e| wasp(text(e)))?;
    let mut backup_before_term = None;
    let mut skipped_before_term = None;
    if !step {
        let wait = *TERM_AFTER.lock().unwrap_or_else(|p| p.into_inner());
        if !wait.is_zero() && kill_at.is_none() && !hang {
            std::thread::sleep(wait);
        }
        backup_before_term = Some(super::fingerprint(&dir.join("backup")));
        skipped_before_term = stops_skipped(dir);
        signal("TERM", &pid);
    }
    let first = Instant::now();
    // In the upgrade step: no second SIGTERM, and no SIGKILL at 20 s.
    let mut second = step;
    let mut step_ended = false;
    let mut aside_before_term = false;
    let mut writes: Vec<String> = Vec::new();
    let mut after_term = false;
    let mut killed_at = None;
    let mut log = fs::File::open(&trace).map_err(|e| wasp(text(e)))?;
    let mut offset = 0u64;
    let mut partial = String::new();
    loop {
        let mut buf = Vec::new();
        log.seek(SeekFrom::Start(offset))
            .map_err(|e| wasp(text(e)))?;
        offset += log.read_to_end(&mut buf).map_err(|e| wasp(text(e)))? as u64;
        partial.push_str(&String::from_utf8_lossy(&buf));
        while let Some(at) = partial.find('\n') {
            let line: String = partial.drain(..=at).collect();
            if step && line.contains(".step-begins") {
                after_term = true;
            } else if step && line.contains(".step-ends") {
                step_ended = true;
            } else if !step && line.contains("--- SIGTERM") {
                after_term = true;
            } else if !after_term && puts_aside(&line) {
                aside_before_term = true;
            } else if after_term && !step_ended && begins_call(&line) {
                writes.push(line.trim_end().to_owned());
            }
        }
        let ended = matches!(child.try_wait(), Ok(Some(_)));
        if ended {
            break;
        }
        if let Some(j) = kill_at
            && killed_at.is_none()
            && writes.len() >= j
        {
            signal("KILL", &pid);
            killed_at = Some(writes[j - 1].clone());
        }
        if !second && first.elapsed() >= Duration::from_secs(1) {
            signal("TERM", &pid);
            second = true;
        }
        if !step && killed_at.is_none() && first.elapsed() >= SHIM_KILL {
            signal("KILL", &pid);
            killed_at = Some("the 20 s SIGKILL".to_owned());
        }
        if first.elapsed() > FAILSAFE {
            let _ = child.kill();
            return Err(Failed::Nothing(
                "the site did not end after its SIGKILL".to_owned(),
            ));
        }
        std::thread::sleep(Duration::from_millis(1));
    }
    let took = first.elapsed();
    let exit = child.wait().ok().and_then(|s| s.code());
    let after = AFTER_STOP.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if let Some(cmd) = after {
        let ran = Command::new("sh").arg("-c").arg(&cmd).status();
        if !ran.is_ok_and(|s| s.success()) {
            return Err(Failed::Nothing(format!("--after-stop {cmd:?} failed")));
        }
    }
    Ok(Stop {
        writes,
        killed_at,
        took,
        aside_before_term,
        exit,
        backup_before_term,
        skipped_before_term,
    })
}

/// What a stop left: the stop's own facts, then the same check as a power
/// cut's.
fn judge(dir: &Path, sealed: bool, stop: &Stop, hang: bool) -> Result<String, Failed> {
    let first = kill_mode() == KILL_UPGRADE_STOP && stop.killed_at.is_none() && !hang;
    let caught = first && in_db_step(stop);
    let landed = if caught {
        "the stop came in the pass's database step"
    } else {
        "the stop came after the pass's database step"
    };
    match judge_stop(dir, sealed, stop, hang) {
        Err(Failed::Wasp(why)) if first => Err(Failed::Wasp(format!("{why}; {landed}"))),
        Ok(_) if first && !caught && WANT_DB_STEP.load(Ordering::Relaxed) => Err(Failed::Nothing(
            format!("{landed}: the disk was not slow enough to catch it there"),
        )),
        Ok(said) if first => Ok(format!("{said}; {landed}")),
        other => other,
    }
}

/// [`judge`] without where the first stop after an upgrade landed.
fn judge_stop(dir: &Path, sealed: bool, stop: &Stop, hang: bool) -> Result<String, Failed> {
    let wasp = Failed::Wasp;
    let acked = parse_acks(&fs::read_to_string(with_suffix(dir, "acks")).unwrap_or_default())
        .map_err(wasp)?;
    let record = fs::read_to_string(dir.join("last-run")).unwrap_or_default();
    let said_stopped = record.lines().any(|l| l.starts_with("stopped "));
    let closed = dir.join("nex").join("CLOSED").exists();
    // The upgrade step runs with the site stopped: the record is the
    // earlier build's.
    if said_stopped && !closed && !stepping() {
        return Err(wasp(
            "the record says the site stopped cleanly, and the database has no record of \
             its close"
                .to_owned(),
        ));
    }
    let mut said = String::new();
    match &stop.killed_at {
        Some(at) if at == "the 20 s SIGKILL" && hang => {
            said.push_str(&format!(
                "a file read of the stop's pass hung past the 20 s SIGKILL; database closed: \
                 {closed}, the record says stopped: {said_stopped}"
            ));
        }
        Some(at) if at == "the 20 s SIGKILL" => {
            // The state it left is checked all the same.
            let after = match check(dir, &acked, sealed) {
                Ok(()) => "the state it left passes the check".to_owned(),
                Err(e) => format!("and the state it left fails the check: {e}"),
            };
            return Err(wasp(format!(
                "the stop outlasted 20 s and was killed; the database closed: {closed}; {after}"
            )));
        }
        Some(at) => {
            said.push_str(&format!(
                "killed at {}; database closed: {closed}, the record says stopped: \
                 {said_stopped}",
                short(at)
            ));
        }
        None if hang => {
            // The stop leaves the hung pass behind at its deadline, and the
            // process ends with it: the database can't close under it.
            said.push_str(&format!(
                "a file read of the stop's pass hung; the stop ended on its own in {} ms \
                 without it; database closed: {closed}, the record says stopped: \
                 {said_stopped}",
                stop.took.as_millis()
            ));
        }
        None if stepping() => {
            said.push_str(&format!("ran to its end in {} ms", stop.took.as_millis()));
        }
        None => {
            let result = fs::read_to_string(with_suffix(dir, "result")).unwrap_or_default();
            // After an upgrade the folder holds no finished backup since
            // the copy was put aside: a restore goes to that copy, not to
            // an earlier backup here.
            let said_log = fs::read_to_string(with_suffix(dir, "stderr")).unwrap_or_default();
            let skipped_here = said_log.contains("no stop backup")
                || said_log.contains("no time left for the stop backup");
            let made_none = kill_mode() == KILL_STOP
                && (result
                    .split_whitespace()
                    .any(|r| r == "backup_stop_skipped=1")
                    || said_log.contains("no stop backup")
                    || said_log.contains("no time left for the stop backup"));
            // The stop finished a pass of its own: no running mark, not cut
            // short, not skipped, and the database closed.
            let own_pass = kill_mode() == KILL_STOP
                && !made_none
                && closed
                && result.split_whitespace().any(|r| r == "running=false")
                && result
                    .split_whitespace()
                    .any(|r| r == "backup_restore_cut_short=0");
            if kill_mode() == KILL_STOP {
                super::STOP_OWN_PASS.store(own_pass, Ordering::Relaxed);
                FIRST_MADE_NONE.store(made_none, Ordering::Relaxed);
                *FIRST_AGE.lock().unwrap_or_else(|p| p.into_inner()) =
                    result_field(&result, "backup_restore_age_s");
            }
            let mut strict = Vec::new();
            // A stop that makes no backup of its own counts itself in the
            // folder's STOP-SKIPPED: one more than before the stop.
            if (made_none || (kill_mode() == KILL_RESTART_STOP && skipped_here))
                && stop.killed_at.is_none()
            {
                let want = stop.skipped_before_term.unwrap_or(0) + 1;
                let now = stops_skipped(dir);
                if now != Some(want) {
                    strict.push(format!(
                        "the stop made no backup of its own, and STOP-SKIPPED says {}, not {want}",
                        now.map_or("nothing".to_owned(), |n| n.to_string())
                    ));
                }
            }
            // A new pass never costs the one before it by accident: the stop's
            // pass added to the same backup, so every point of the last
            // finished pass is in it, or it began a new base and that pass's
            // backup stands aside with its mark.
            if own_pass
                && let Some((n, _, position)) = super::Model::of(&acked).last_good()
                && !said_log.lines().any(|l| {
                    l.contains("\"backup made\"")
                        && l.contains("\"when\":\"stop\"")
                        && l.contains("\"incremental\":true")
                })
                && !old_copy_at(&dir.join("backup"), position)
            {
                strict.push(format!(
                    "the stop's own pass began a new base, and no copy aside holds pass {n} at {position}"
                ));
            }
            if made_none {
                if std::env::var("OUTAGE_STOP_PASS").as_deref() == Ok("required") {
                    strict.push("the stop made no pass of its own where it has to".to_owned());
                }
                if stop.backup_before_term != Some(super::fingerprint(&dir.join("backup"))) {
                    strict.push(
                        "the stop made no pass of its own, and the backup folder is not as it was before the stop"
                            .to_owned(),
                    );
                }
            }
            if kill_mode() == KILL_RESTART_STOP && FIRST_MADE_NONE.load(Ordering::Relaxed) {
                if !result.split_whitespace().any(|r| r == "running=false") {
                    strict.push(
                        "after a stop that made no pass, the next start's pass did not finish"
                            .to_owned(),
                    );
                }
                let (was, now) = (
                    *FIRST_AGE.lock().unwrap_or_else(|p| p.into_inner()),
                    result_field(&result, "backup_restore_age_s"),
                );
                if let (Some(was), Some(now)) = (was, now)
                    && now >= was
                    && was > 0
                {
                    strict.push(format!(
                        "after a stop that made no pass, the restore's age did not fall ({was} s, then {now} s)"
                    ));
                }
            }
            let want: &[&str] = if kill_mode() == KILL_RESTART_STOP {
                // The next start's pass may finish before its stop comes.
                &[
                    "closed_in_the_stop=true",
                    "backup_failures=0",
                    "site_exit_ok=true",
                ]
            } else if kill_mode() == KILL_UPGRADE_STOP {
                &[
                    "closed_in_the_stop=true",
                    "running=true",
                    "backup_failures=0",
                    "site_exit_ok=true",
                ]
            } else if own_pass {
                &[
                    "closed_in_the_stop=true",
                    "running=false",
                    "backup_failures=0",
                    "backup_restore_cut_short=0",
                    "site_exit_ok=true",
                ]
            } else if made_none {
                // The stop made no pass of its own: the folder is as the
                // last pass left it.
                &[
                    "closed_in_the_stop=true",
                    "running=false",
                    "backup_failures=0",
                    "site_exit_ok=true",
                ]
            } else {
                &[
                    "closed_in_the_stop=true",
                    "running=true",
                    "backup_failures=0",
                    "backup_restore_cut_short=1",
                    "site_exit_ok=true",
                ]
            };
            let missing: Vec<&str> = want
                .iter()
                .copied()
                .filter(|w| !result.split_whitespace().any(|r| r == *w))
                .collect();
            // After a clean stop the next start finds the database closed,
            // and makes no copy of a folder it wasn't.
            let copied = kill_mode() == KILL_RESTART_STOP
                && LEFT_CLOSED.load(Ordering::Relaxed)
                && dir.join("nex.crash-copies").exists();
            let exit_ok = stop.exit == Some(0);
            if !strict.is_empty() {
                let left = match check(dir, &acked, sealed) {
                    Ok(()) => "the check accepts what it left".to_owned(),
                    Err(e) => format!("the check of what it left: {e}"),
                };
                return Err(wasp(format!("{}; {left}", strict.join("; "))));
            }
            if !missing.is_empty() || !closed || !said_stopped || !exit_ok || copied {
                // What it left goes through the check all the same.
                let left = match check(dir, &acked, sealed) {
                    Ok(()) => "the check accepts what it left".to_owned(),
                    Err(e) => format!("the check of what it left: {e}"),
                };
                let exit = stop.exit.map_or("none".to_owned(), |c| c.to_string());
                let copy = if copied {
                    "; the next start copied the folder as if it had not closed"
                } else {
                    ""
                };
                return Err(wasp(format!(
                    "the stop ended on its own, and is not as it must be: {} (wanted {}); \
                     database closed: {closed}, the record says stopped: {said_stopped}, exit \
                     code {exit}{copy}; {left}",
                    result.trim(),
                    missing.join(", ")
                )));
            }
            if stop.took >= wasp::STOP_TIME {
                return Err(wasp(format!(
                    "the stop took {} ms, past its {} s",
                    stop.took.as_millis(),
                    wasp::STOP_TIME.as_secs()
                )));
            }
            let how = if own_pass {
                "own pass finished, the database closed in the stop"
            } else if made_none {
                "no pass of its own, the database closed in the stop"
            } else {
                "the pass cut short, not a failure, the database closed in the stop"
            };
            said.push_str(&format!(
                "ended on its own in {} ms: {how}{}",
                stop.took.as_millis(),
                times(&said_log)
            ));
        }
    }
    check(dir, &acked, sealed).map_err(wasp)?;
    Ok(said)
}

/// Copies the site's folder `from`, as a stop left it, to `to`, with its
/// acknowledgements. A copy elsewhere is for keeping: the record of the
/// upgrade step's acceptance holds only where it was written.
fn copy_left(from: &Path, to: &Path) -> Result<(), String> {
    let ran = Command::new("cp").arg("-a").arg(from).arg(to).status();
    if !ran.is_ok_and(|s| s.success()) {
        return Err(format!("{} could not be copied", from.display()));
    }
    fs::copy(with_suffix(from, "acks"), with_suffix(to, "acks")).map_err(text)?;
    Ok(())
}

/// With `--then-restart`: the next start on what the first stop left
/// (`left`), stopped once, then its open of the database cut by a SIGKILL
/// at each write (or a spread of `points` of them).
fn restarts(tally: &mut Tally, left: &Path, points: usize) {
    let mode = kill_mode();
    let wrong = tally.wrong.len();
    let nothing = tally.nothing.len();
    let counts = (tally.killed_open, tally.killed_closed, tally.never_came);
    // A first stop that failed keeps its folder, as its check left it.
    // and its logs, which the next start's would take the place of.
    let first = tally.base.join("no-kill");
    let checked = tally.base.join("no-kill.checked");
    if first.exists() {
        let _ = fs::rename(&first, &checked);
    }
    for what in ["acks", "ready", "began", "result", "strace", "stderr"] {
        let _ = fs::rename(with_suffix(&first, what), with_suffix(&checked, what));
    }
    LEFT_CLOSED.store(left.join("nex").join("CLOSED").exists(), Ordering::Relaxed);
    KILL_MODE.store(KILL_RESTART_STOP, Ordering::Relaxed);
    tally.from = Some(left.to_path_buf());
    super::RESTART_LEG.store(true, Ordering::Relaxed);
    super::RESTORE_AT_NOW.store(FIRST_MADE_NONE.load(Ordering::Relaxed), Ordering::Relaxed);
    tally.one("restart-stop".to_owned(), None, false);
    super::RESTART_LEG.store(false, Ordering::Relaxed);
    super::RESTORE_AT_NOW.store(false, Ordering::Relaxed);
    KILL_MODE.store(KILL_RESTART_STEP, Ordering::Relaxed);
    let mut cut = 0;
    let mut m = 0;
    if let Some(first) = tally.one("restart-open".to_owned(), None, false) {
        m = first.writes.len();
        let picks: Vec<usize> = if m <= points {
            (1..=m).collect()
        } else {
            let mut p: Vec<usize> = (0..points)
                .map(|i| 1 + i * (m - 1) / (points - 1))
                .collect();
            p.dedup();
            p
        };
        for &j in &picks {
            tally.one(format!("restart-open-write-{j}-of-{m}"), Some(j), false);
        }
        cut = picks.len();
    }
    tally.from = None;
    (tally.killed_open, tally.killed_closed, tally.never_came) = counts;
    KILL_MODE.store(mode, Ordering::Relaxed);
    println!(
        "kill ({}): the next start on what the first stop left: one stop, then {m} writes in \
         its open of the database, {cut} of them cut by a SIGKILL; {} failed, {} proved nothing",
        tally.store(),
        tally.wrong.len() - wrong,
        tally.nothing.len() - nothing
    );
}

/// A trace line, short: the call and its first argument.
fn short(line: &str) -> String {
    let rest = call_of(line).trim();
    let mut s: String = rest.chars().take(90).collect();
    if rest.chars().count() > 90 {
        s.push_str("...");
    }
    s
}

/// `kill [--sealed] [--from stop|upgrade-stop|upgrade-step] [--earlier EXE]
/// [--points N] [--first-only] [--in-db-step] [--after-stop CMD] [--then-restart]
/// [--term-after MS] [--after-upgrade CMD] [--failures FILE] [DIR]`.
pub(super) fn kill(args: &[String]) -> Result<(), String> {
    let sealed = args.iter().any(|a| a == "--sealed");
    let mut points = 60usize;
    let mut base = None;
    let mut failures = None;
    let mut first_only = false;
    let mut then_restart = false;
    let mut mode = KILL_STOP;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--sealed" => {}
            "--first-only" => first_only = true,
            "--then-restart" => then_restart = true,
            "--term-after" => {
                let ms: u64 = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .ok_or("--term-after MS")?;
                *TERM_AFTER.lock().unwrap_or_else(|p| p.into_inner()) = Duration::from_millis(ms);
            }
            "--in-db-step" => WANT_DB_STEP.store(true, Ordering::Relaxed),
            "--after-stop" => {
                *AFTER_STOP.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(it.next().ok_or("--after-stop CMD")?.clone());
            }
            "--earlier" => super::set_earlier(it.next().ok_or("--earlier EXE")?),
            "--after-upgrade" => {
                *AFTER_UPGRADE.lock().unwrap_or_else(|p| p.into_inner()) =
                    Some(it.next().ok_or("--after-upgrade CMD")?.clone());
            }
            "--from" => {
                mode = match it.next().map(String::as_str) {
                    Some("stop") => KILL_STOP,
                    Some("upgrade-stop") => KILL_UPGRADE_STOP,
                    Some("upgrade-step") => KILL_UPGRADE_STEP,
                    _ => return Err("--from stop|upgrade-stop|upgrade-step".to_owned()),
                };
            }
            "--points" => {
                points = it
                    .next()
                    .and_then(|v| v.parse().ok())
                    .filter(|p| *p >= 2)
                    .ok_or("--points N, at least 2")?;
            }
            "--failures" => failures = Some(PathBuf::from(it.next().ok_or("--failures FILE")?)),
            other if !other.starts_with("--") => base = Some(PathBuf::from(other)),
            other => return Err(format!("unknown argument {other}")),
        }
    }
    KILL_MODE.store(mode, Ordering::Relaxed);
    match mode {
        KILL_STOP => super::FROM.store(STOP, Ordering::Relaxed),
        #[cfg(not(feature = "earlier"))]
        KILL_UPGRADE_STOP => super::FROM.store(UPGRADE_STOP, Ordering::Relaxed),
        #[cfg(not(feature = "earlier"))]
        _ => super::FROM.store(UPGRADE, Ordering::Relaxed),
        #[cfg(feature = "earlier")]
        _ => return Err("kill --from upgrade-*: not for the earlier build".to_owned()),
    }
    if mode != KILL_STOP && !sealed {
        return Err("kill --from upgrade-*: sealed only".to_owned());
    }
    if mode != KILL_STOP
        && super::EARLIER
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .is_none()
    {
        return Err("kill --from upgrade-*: --earlier EXE, the earlier build".to_owned());
    }
    let base = base.unwrap_or_else(|| {
        std::env::temp_dir().join(format!("outage-wasp-kill-{}", std::process::id()))
    });
    fs::create_dir_all(&base).map_err(text)?;
    let mut tally = Tally {
        base,
        sealed,
        nothing: Vec::new(),
        wrong: Vec::new(),
        killed_open: 0,
        killed_closed: 0,
        never_came: 0,
        from: None,
        keep: None,
    };
    let left = tally.base.join("left");
    if then_restart {
        let _ = fs::remove_dir_all(&left);
        tally.keep = Some(left.clone());
    }
    let first = tally.one("no-kill".to_owned(), None, false);
    tally.keep = None;
    if then_restart {
        if left.exists() {
            restarts(&mut tally, &left, points);
        } else {
            tally
                .nothing
                .push("the next start: the first stop left nothing to start on".to_owned());
        }
    }
    let Some(first) = first else {
        return tally.finish(0, 0, failures.as_deref());
    };
    let m = first.writes.len();
    if first_only {
        return tally.finish(m, 0, failures.as_deref());
    }
    let picks: Vec<usize> = if m <= points {
        (1..=m).collect()
    } else {
        let mut p: Vec<usize> = (0..points)
            .map(|i| 1 + i * (m - 1) / (points - 1))
            .collect();
        p.dedup();
        p
    };
    for &j in &picks {
        tally.one(format!("write-{j}-of-{m}"), Some(j), false);
    }
    // A read of the stop's pass that hangs: the 20 s SIGKILL lands in it.
    if mode != KILL_UPGRADE_STEP {
        tally.one("read-hangs".to_owned(), None, true);
    }
    tally.finish(m, picks.len(), failures.as_deref())
}

/// The stops so far.
struct Tally {
    base: PathBuf,
    sealed: bool,
    /// Stops that prove nothing.
    nothing: Vec<String>,
    /// Stops that fail, and why.
    wrong: Vec<(String, String)>,
    /// Stops cut by a SIGKILL at their write, the database not closed yet.
    killed_open: usize,
    /// The same, the database closed by then.
    killed_closed: usize,
    /// Stops that ended before their write came: they made fewer writes
    /// than the first.
    never_came: usize,
    /// The next start's stops run on a copy of this folder.
    from: Option<PathBuf>,
    /// The first stop's folder is copied here, as it left it, before its
    /// check.
    keep: Option<PathBuf>,
}

impl Tally {
    fn store(&self) -> &'static str {
        if self.sealed { "sealed" } else { "plain" }
    }

    /// One stop, `name`, judged. Its folder is kept when it fails.
    fn one(&mut self, name: String, kill_at: Option<usize>, hang: bool) -> Option<Stop> {
        let store = self.store();
        let from = self.from.clone();
        // The next start runs where the first stop ran: the record of the
        // upgrade step's acceptance holds for that folder only.
        let dir = if from.is_some() {
            self.base.join("no-kill")
        } else {
            self.base.join(&name)
        };
        let keep = self.keep.clone();
        let outcome =
            one_stop(&dir, self.sealed, kill_at, hang, from.as_deref()).and_then(|stop| {
                if let Some(keep) = &keep {
                    copy_left(&dir, keep).map_err(Failed::Nothing)?;
                }
                // Before the check opens the database, which takes its record
                // of the close away.
                let closed = dir.join("nex").join("CLOSED").exists();
                judge(&dir, self.sealed, &stop, hang).map(|said| (stop, said, closed))
            });
        match outcome {
            Ok((stop, said, closed)) => {
                let said = match (kill_at, &stop.killed_at) {
                    (Some(_), Some(_)) if closed => {
                        self.killed_closed += 1;
                        said
                    }
                    (Some(_), Some(_)) => {
                        self.killed_open += 1;
                        said
                    }
                    (Some(j), None) => {
                        self.never_came += 1;
                        format!("its write {j} never came; {said}")
                    }
                    _ => said,
                };
                println!("kill ({store}, {name}): {said}");
                for what in ["acks", "ready", "began", "result", "strace", "stderr"] {
                    let _ = fs::remove_file(with_suffix(&dir, what));
                }
                for what in ["step-begins", "step-ends"] {
                    let _ = fs::remove_dir(with_suffix(&dir, what));
                }
                let _ = fs::remove_dir_all(&dir);
                Some(stop)
            }
            Err(Failed::Nothing(why)) => {
                println!("kill ({store}, {name}): proves nothing: {why}");
                self.nothing.push(name);
                None
            }
            Err(Failed::Wasp(why)) => {
                println!("kill ({store}, {name}): fails");
                if from.is_some() {
                    let to = self.base.join(&name);
                    let _ = fs::rename(&dir, &to);
                    for what in ["acks", "ready", "began", "result", "strace", "stderr"] {
                        let _ = fs::rename(with_suffix(&dir, what), with_suffix(&to, what));
                    }
                }
                self.wrong.push((name, why));
                None
            }
        }
    }

    fn finish(&self, m: usize, picks: usize, failures: Option<&Path>) -> Result<(), String> {
        let store = self.store();
        if !self.wrong.is_empty() {
            let mut report = format!("kill ({store}): {} stops fail:", self.wrong.len());
            for (name, why) in &self.wrong {
                report.push_str(&format!("\n  {name}: {why}"));
            }
            return Err(match failures {
                Some(file) => {
                    fs::write(file, format!("{report}\n")).map_err(text)?;
                    format!(
                        "kill ({store}): {} stops fail; the report is in {}",
                        self.wrong.len(),
                        file.display()
                    )
                }
                None => report,
            });
        }
        if !self.nothing.is_empty() {
            eprintln!(
                "kill ({store}): the test timed out on {} stops and proves nothing for them",
                self.nothing.len()
            );
            std::process::exit(2);
        }
        let what = match kill_mode() {
            KILL_UPGRADE_STEP => "in the upgrade step, which ran to its end the first time",
            KILL_UPGRADE_STOP => {
                "after the SIGTERM in the first pass after the upgrade, in the first stop, which \
                 ran to its end"
            }
            _ => "after the SIGTERM in the first stop, which ran to its end",
        };
        let hung = if kill_mode() == KILL_UPGRADE_STEP || picks == 0 {
            ""
        } else {
            "; one stop with a read of its pass that hung"
        };
        println!(
            "kill ({store}): {m} writes {what}; of {picks} stops cut at a write, {} were cut \
             there with the database not yet closed and {} after it closed, {} ended before \
             their write came{hung}; every state checked as a power cut's",
            self.killed_open, self.killed_closed, self.never_came
        );
        Ok(())
    }
}
