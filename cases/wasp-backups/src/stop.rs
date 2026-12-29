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

use std::{
    fs,
    io::{Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    process::{Command, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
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
/// run out (and a second more). Before the stop, nothing is held.
fn hold() {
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
    if let Some(until) = until {
        let now = Instant::now();
        if until > now {
            std::thread::sleep(until - now);
        }
    }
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
    if signals {
        fs::write(
            with_suffix(dir, "ready"),
            format!("{}\n", std::process::id()),
        )
        .map_err(text)?;
        let _ = system.run();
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
    let closed = state.closed_in_the_stop();
    if signals {
        fs::write(
            with_suffix(dir, "result"),
            format!(
                "closed_in_the_stop={closed} running={running} backup_failures={failures} \
                 backup_restore_cut_short={cut_short}\n"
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
    if args.iter().any(|a| a == "--hang") {
        *HOLD_PAST.lock().unwrap_or_else(|p| p.into_inner()) = HANG;
    }
    super::FROM.store(STOP, Ordering::Relaxed);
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
}

fn signal(name: &str, pid: &str) {
    let _ = Command::new("kill")
        .arg(format!("-{name}"))
        .arg(pid)
        .stderr(Stdio::null())
        .status();
}

/// A line of an `strace -f` log that begins a system call, not one that
/// resumes it or says a signal or an exit.
fn begins_call(line: &str) -> bool {
    let rest = line.split_once(' ').map_or(line, |(_, r)| r).trim_start();
    rest.chars().next().is_some_and(|c| c.is_ascii_lowercase()) && rest.contains('(')
}

/// One stop of a fresh site in `dir`: SIGTERM, a second one a second later,
/// and, with `kill_at`, a SIGKILL once that many writes are seen after the
/// first; without, a SIGKILL only at 20 s.
fn one_stop(dir: &Path, sealed: bool, kill_at: Option<usize>, hang: bool) -> Result<Stop, Failed> {
    let wasp = Failed::Wasp;
    for what in ["acks", "ready", "began", "result", "strace", "stderr"] {
        let _ = fs::remove_file(with_suffix(dir, what));
    }
    let _ = fs::remove_dir_all(dir);
    let me = std::env::current_exe().map_err(|e| wasp(text(e)))?;
    let trace = with_suffix(dir, "strace");
    let stderr = fs::File::create(with_suffix(dir, "stderr")).map_err(|e| wasp(text(e)))?;
    let mut cmd = Command::new("strace");
    cmd.arg("-f")
        .arg("-qq")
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
    signal("TERM", &pid);
    let first = Instant::now();
    let mut second = false;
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
            if line.contains("--- SIGTERM") {
                after_term = true;
            } else if after_term && begins_call(&line) {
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
        if killed_at.is_none() && first.elapsed() >= SHIM_KILL {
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
    let _ = child.wait();
    Ok(Stop {
        writes,
        killed_at,
        took,
    })
}

/// What a stop left: the stop's own facts, then the same check as a power
/// cut's.
fn judge(dir: &Path, sealed: bool, stop: &Stop, hang: bool) -> Result<String, Failed> {
    let wasp = Failed::Wasp;
    let acked = parse_acks(&fs::read_to_string(with_suffix(dir, "acks")).unwrap_or_default())
        .map_err(wasp)?;
    let record = fs::read_to_string(dir.join("last-run")).unwrap_or_default();
    let said_stopped = record.lines().any(|l| l.starts_with("stopped "));
    let closed = dir.join("nex").join("CLOSED").exists();
    if said_stopped && !closed {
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
            return Err(wasp(format!(
                "the stop outlasted 20 s and was killed; the database closed: {closed}"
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
        None => {
            let result = fs::read_to_string(with_suffix(dir, "result")).unwrap_or_default();
            let want = [
                "closed_in_the_stop=true",
                "running=true",
                "backup_failures=0",
                "backup_restore_cut_short=1",
            ];
            let missing: Vec<&str> = want
                .iter()
                .copied()
                .filter(|w| !result.split_whitespace().any(|r| r == *w))
                .collect();
            if !missing.is_empty() || !closed || !said_stopped {
                return Err(wasp(format!(
                    "the stop ended on its own, and is not as it must be: {} (wanted {}); \
                     database closed: {closed}, the record says stopped: {said_stopped}",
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
            said.push_str(&format!(
                "ended on its own in {} ms: the pass cut short, not a failure, the database \
                 closed in the stop",
                stop.took.as_millis()
            ));
        }
    }
    check(dir, &acked, sealed).map_err(wasp)?;
    Ok(said)
}

/// A trace line, short: the call and its first argument.
fn short(line: &str) -> String {
    let rest = line.split_once(' ').map_or(line, |(_, r)| r).trim();
    let mut s: String = rest.chars().take(90).collect();
    if rest.chars().count() > 90 {
        s.push_str("...");
    }
    s
}

/// `kill [--sealed] [--points N] [--failures FILE] [DIR]`.
pub(super) fn kill(args: &[String]) -> Result<(), String> {
    let sealed = args.iter().any(|a| a == "--sealed");
    let mut points = 60usize;
    let mut base = None;
    let mut failures = None;
    let mut it = args.iter();
    while let Some(a) = it.next() {
        match a.as_str() {
            "--sealed" => {}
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
    super::FROM.store(STOP, Ordering::Relaxed);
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
    };
    let Some(first) = tally.one("no-kill".to_owned(), None, false) else {
        return tally.finish(0, 0, failures.as_deref());
    };
    let m = first.writes.len();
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
    tally.one("read-hangs".to_owned(), None, true);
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
}

impl Tally {
    fn store(&self) -> &'static str {
        if self.sealed { "sealed" } else { "plain" }
    }

    /// One stop, `name`, judged. Its folder is kept when it fails.
    fn one(&mut self, name: String, kill_at: Option<usize>, hang: bool) -> Option<Stop> {
        let (dir, store) = (self.base.join(&name), self.store());
        let outcome = one_stop(&dir, self.sealed, kill_at, hang).and_then(|stop| {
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
        println!(
            "kill ({store}): {m} writes after the SIGTERM in the first stop, which ran to its \
             end; of {picks} stops cut at a write, {} were cut there with the database not yet \
             closed and {} after it closed, {} ended before their write came; one stop with a \
             read of its pass that hung; every state checked as a power cut's",
            self.killed_open, self.killed_closed, self.never_came
        );
        Ok(())
    }
}
