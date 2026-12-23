//! The crash scenario of wasp's originals store, run on outage's kernel
//! backend.
//!
//! ```text
//! wasp-originals-case dry [--sealed] [--passes] [--stop-after N] [DIR]
//! wasp-originals-case kernel --fs ext4|xfs --work DIR --mount DIR [--sealed] [--passes]
//!                            [--subsets N] [--block BYTES] [--second N] [--failures FILE]
//! ```
//!
//! `dry` runs the workload in a plain directory and the check once on what
//! it left: no power cut.
//!
//! `kernel` runs the workload on a real file system over `dm-log-writes`
//! and the check on every state a power cut could have left the device in:
//! after each logged entry, with subsets of the writes still in the
//! device's cache, and with each write torn at a block boundary. Up to
//! `--second` more states (default 2000) come from a second power cut
//! during the writes the check itself does when it opens the site again.
//! It needs Linux, root or passwordless `sudo`, and the `dm-log-writes`
//! module.
//!
//! `--sealed` runs it the way a site with a master secret keeps its
//! originals: the files sealed, the database keyed from the same secret
//! (a new one, made for the run). Without it the files are plain.
//!
//! `--passes` runs the second workload, about backup passes that don't
//! finish whole: one with a file it can't read, then passes that can't
//! list the files at all after restarts, each putting the backup before it
//! aside. The folder's README says what each workload does.
//!
//! With `--failures FILE`, the report of a crash state that fails goes to
//! that file and only the fact is printed. The CI jobs encrypt the file.
//!
//! What is wasp's: the originals store, its blob files, its records in
//! nex-db, the sweep and the backup functions, all as a site runs them.
//! What is outage's: the device, the marks, the states and the report. The
//! folder's README says what is covered and what is not.

use std::{
    collections::{BTreeMap, HashSet},
    env,
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Arc, Mutex,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use outage::{
    Acks, Budget, Outage,
    kernel::{FileSystem, Kernel},
};
use wasp::{
    backup::{Blobs, RestorePoint},
    blob::{
        self, BlobError, BlobId, BlobKeys, BlobStore, BlobUsage, LocalFiles, Name, Objects,
        Pending, ReadSeek,
    },
    nex::{NexAuth, NexDb},
    originals::{
        DELETE_GRACE, DiskGuard, ORPHAN_GRACE, Original, OriginalKey, OriginalRecords,
        OriginalStores, OriginalType, Originals,
    },
};

const USAGE: &str = "usage: wasp-originals-case dry [--sealed] [--passes] [--stop-after N] [DIR]
       wasp-originals-case kernel --fs ext4|xfs --work DIR --mount DIR [--sealed] [--passes] \
[--subsets N] [--block BYTES] [--second N] [--failures FILE]";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let outcome = match args.first().map(String::as_str) {
        Some("dry") => dry(&args[1..]),
        Some("kernel") => Options::parse(&args[1..]).and_then(|o| kernel(&o)),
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

/// The workload and the check once, with no power cut.
fn dry(args: &[String]) -> Result<(), String> {
    let sealed = args.iter().any(|a| a == "--sealed");
    let passes = args.iter().any(|a| a == "--passes");
    if let Some(at) = args.iter().position(|a| a == "--stop-after") {
        let n = args
            .get(at + 1)
            .and_then(|n| n.parse().ok())
            .ok_or("--stop-after N")?;
        STOP_AFTER.store(n, Ordering::Relaxed);
    }
    let dir = args
        .iter()
        .enumerate()
        .find(|(i, a)| !a.starts_with("--") && (*i == 0 || args[i - 1] != "--stop-after"))
        .map(|(_, a)| a);
    let (dir, ours) = match dir {
        Some(dir) => (PathBuf::from(dir), false),
        None => (
            env::temp_dir().join(format!("outage-wasp-originals-{}", std::process::id())),
            true,
        ),
    };
    let result = outage::dry_run(
        &dir,
        |dir: &Path, acks: &mut Acks<Ack>| run_workload(dir, acks, sealed, passes),
        |dir: &Path, acked: &[Ack]| check(dir, acked, sealed),
    );
    if ours {
        let _ = std::fs::remove_dir_all(&dir);
    }
    let pushed = result.map_err(text)?;
    println!(
        "no power cut ({}, {}): the workload pushed {pushed} acknowledgements and attempts, \
         and the check accepts what it left",
        if sealed { "sealed" } else { "plain" },
        if passes { "backup passes" } else { "originals" }
    );
    backups_said(None)
}

/// What `kernel` was asked for.
struct Options {
    fs: FileSystem,
    work: PathBuf,
    mount: PathBuf,
    sealed: bool,
    passes: bool,
    subsets: usize,
    block: u64,
    second: usize,
    failures: Option<String>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let (mut fs, mut work, mut mount, mut failures) = (None, None, None, None);
        let (mut subsets, mut block, mut second, mut sealed) = (32usize, 4096u64, 2000usize, false);
        let mut passes = false;
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or(format!("{arg} needs a value"));
            match arg.as_str() {
                "--fs" => fs = Some(value()?.clone()),
                "--work" => work = Some(value()?.clone()),
                "--mount" => mount = Some(value()?.clone()),
                "--sealed" => sealed = true,
                "--passes" => passes = true,
                "--subsets" => subsets = value()?.parse().map_err(text)?,
                "--block" => block = value()?.parse().map_err(text)?,
                "--second" => second = value()?.parse().map_err(text)?,
                "--failures" => failures = Some(value()?.clone()),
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
            passes,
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
    let (sealed, passes) = (options.sealed, options.passes);
    let result = outage.run(
        |dir: &Path, acks: &mut Acks<Ack>| run_workload(dir, acks, sealed, passes),
        |dir: &Path, acked: &[Ack]| check(dir, acked, sealed),
    );
    let report = match result {
        Ok(report) => report,
        Err(outage::Error::Failed(failure)) => {
            return Err(options.failed("power cut", &failure.to_string()));
        }
        Err(other) => return Err(text(other)),
    };
    println!(
        "{} ({}, {})",
        report,
        if sealed { "sealed" } else { "plain" },
        if passes { "backup passes" } else { "originals" }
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
    println!("checks run, by the last mark before the crash:");
    for (phase, n) in PHASES.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        println!("  {n:>7}  {phase}");
    }
    backups_said(Some(options))
}

// ----- the workload ------------------------------------------------------------

/// The originals the workload keeps, by number: A, B, C, D, E and G with
/// records, F as a file no record names.
const NAMES: [&str; N] = ["A", "B", "C", "D", "E", "F", "G", "H"];

/// How many.
const N: usize = 8;

/// Their sizes: from one block to many, so a torn write can land inside.
const SIZES: [usize; N] = [
    3_000, 70_000, 300_000, 9_000, 150_000, 40_000, 20_000, 50_000,
];

const A: usize = 0;
const B: usize = 1;
const C: usize = 2;
const D: usize = 3;
const E: usize = 4;
const F: usize = 5;
const G: usize = 6;
/// The original whose file the backup passes workload's second pass can't
/// read.
const H: usize = 7;

/// Original `i`'s bytes: a JPEG's first bytes, then a pattern of its own.
fn image(i: usize) -> Vec<u8> {
    let mut v = vec![0xFF, 0xD8, 0xFF, 0xE0];
    v.extend((0..SIZES[i]).map(|j| ((j * (i + 3) + i * 17) % 251) as u8));
    v
}

fn key(i: usize) -> OriginalKey {
    OriginalKey::of(&image(i))
}

fn blob_id(i: usize) -> BlobId {
    BlobId::of(&image(i))
}

/// What the workload tells the check. An attempt is pushed before a change
/// a power cut may leave done or not done; the acknowledgement after it
/// says the call returned.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ack {
    /// The site is open: database, blob folder, originals store.
    Ready,
    /// `put` of original `i` is about to start.
    PutTry(usize),
    /// `put` of original `i` returned `Added`: it is there, not deleted.
    Put(usize),
    DeleteTry(usize),
    /// `delete` of original `i` returned `true`.
    Deleted(usize),
    RestoreTry(usize),
    /// `restore` of original `i` returned `true`.
    Restored(usize),
    /// Original `i`'s bytes are about to go in as a blob with no record.
    OrphanTry(usize),
    Orphan(usize),
    /// The sweep, past both graces, is about to start.
    SweepTry,
    /// The sweep returned, having removed one deleted original and one
    /// file no record named.
    Swept,
    /// Backup `n` is about to start.
    BackupTry(u32),
    /// Backup `n` returned: the database backed up, the files copied, and
    /// every original checked in the copy.
    Backup(u32),
    /// Backup `n` returned having run to its end without one file it could
    /// not read: marked as ended, the file named.
    Ended(u32),
    /// Backup `n` returned not finished: it could not list the files.
    Unfinished(u32),
    /// The backup is about to be put aside before backup `n`, as wasp puts
    /// it aside when the database's log has moved past it.
    SetAside(u32),
    /// The site is closed.
    Closed,
}

/// The clock the originals store reads: now, plus how far the workload
/// moved it on.
#[derive(Clone, Default)]
struct Clock(Arc<AtomicU64>);

impl Clock {
    fn read(&self) -> Arc<dyn Fn() -> SystemTime + Send + Sync> {
        let ahead = self.0.clone();
        Arc::new(move || SystemTime::now() + Duration::from_secs(ahead.load(Ordering::Relaxed)))
    }

    fn set(&self, ahead: Duration) {
        self.0.store(ahead.as_secs(), Ordering::Relaxed);
    }
}

/// One site's originals as wasp opens them at boot.
struct Site {
    db: NexDb,
    files: Arc<LocalFiles>,
    store: Arc<dyn BlobStore>,
    originals: Originals,
}

/// Where the realm's originals are kept, as a site keeps them:
/// `<blobs>/<realm>.originals`.
fn store_root(dir: &Path) -> PathBuf {
    dir.join("blobs").join("users.originals")
}

impl Site {
    /// Opens the site in `dir`: the database (recovering it), the blob
    /// folder (which removes what a cut-short put left in `tmp/` and puts
    /// back what a cut-short removal set aside), and the store. Sealed: the
    /// blob keys and the database's key come from the master secret
    /// `dir/gate.key`, made by the workload before it began.
    fn open(dir: &Path, sealed: bool, clock: &Clock) -> Result<Site, String> {
        let secret = sealed.then(|| dir.join("gate.key"));
        let (db_key, keys) = match &secret {
            Some(path) => {
                let master = wasp::secret::read(path)?;
                let db_key = wasp::secret::derive(&master, wasp::secret::DATABASE_KEY)?;
                (
                    Some(db_key),
                    Some(Arc::new(BlobKeys::from_master(&master)?)),
                )
            }
            None => (None, None),
        };
        let db = NexDb::open_keyed(&dir.join("nex"), Duration::ZERO, db_key.as_deref())
            .map_err(|e| format!("the database does not open: {e}"))?;
        let root = store_root(dir);
        let files = Arc::new(LocalFiles::open(&root).map_err(text)?);
        // As a site marks a new store sealed when it has a master secret.
        if keys.is_some()
            && !files.sealed().map_err(text)?
            && files.list().map_err(text)?.is_empty()
        {
            files.set_sealed(true).map_err(text)?;
        }
        let records: Arc<dyn OriginalRecords> = Arc::new(NexAuth::new(db.clone()));
        let originals = Originals::new(files.clone(), keys.clone(), records, "users")
            .map_err(text)?
            .with_disk(DiskGuard::new(&root))
            .with_clock(clock.read());
        let store = blob::over(files.clone(), keys.as_ref()).map_err(text)?;
        Ok(Site {
            db,
            files,
            store,
            originals,
        })
    }

    /// Lets go of everything, then closes the database.
    fn close(self) -> Result<(), String> {
        let Site {
            db,
            files,
            store,
            originals,
            ..
        } = self;
        drop((files, store, originals));
        db.close(Duration::from_secs(30))
            .map_err(|held| format!("the database did not close: {held} handle(s) held"))
    }
}

/// A new master secret in `path`, on the device before the workload
/// begins.
fn new_secret(path: &Path) -> Result<(), String> {
    let _ = wasp::secret::read_or_create(path)?;
    // Opened for writing: Windows syncs no file opened to read.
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

/// Puts, the same bytes again, deletes, a delete undone by the same bytes
/// put again, a restore, a file no record names, a backup, two more puts,
/// the sweep past both graces, one original put again after the sweep
/// removed it, and a second backup.
fn workload(dir: &Path, acks: &mut Acks<Ack>, sealed: bool) -> Result<(), String> {
    if sealed {
        new_secret(&dir.join("gate.key"))?;
    }
    let clock = Clock::default();
    // A delete is stamped after the files it hides were written, as on a
    // site where the delete comes later.
    clock.set(Duration::from_secs(60));
    let site = Site::open(dir, sealed, &clock)?;
    push(acks, Ack::Ready)?;

    for i in [A, B, C, G] {
        put(&site, acks, i, true)?;
    }
    put(&site, acks, A, false)?;
    delete(&site, acks, B)?;
    // The same bytes again bring a deleted original back.
    put(&site, acks, B, false)?;
    delete(&site, acks, B)?;
    push(acks, Ack::RestoreTry(B))?;
    if !site.originals.restore(&key(B)).map_err(text)? {
        return Err("B was not brought back".to_owned());
    }
    push(acks, Ack::Restored(B))?;
    delete(&site, acks, C)?;
    // G: deleted before the first backup, swept before the second, and
    // never put again.
    delete(&site, acks, G)?;
    // A file no record names, as a put cut short after its file leaves it.
    push(acks, Ack::OrphanTry(F))?;
    let stored = site
        .store
        .put(&mut image(F).as_slice(), u64::MAX)
        .map_err(text)?;
    if stored.id != blob_id(F) {
        return Err("F went in under another id".to_owned());
    }
    push(acks, Ack::Orphan(F))?;

    backup(dir, &site, acks, 1)?;

    for i in [D, E] {
        put(&site, acks, i, true)?;
    }

    // Past the delete grace and the orphan grace: the sweep removes C and G
    // (each its record, then its file) and F.
    clock.set(DELETE_GRACE + ORPHAN_GRACE + Duration::from_secs(24 * 60 * 60));
    push(acks, Ack::SweepTry)?;
    let swept = site.originals.sweep()?;
    if (swept.removed, swept.orphans) != (2, 1) {
        return Err(format!("the sweep removed {swept:?}, not C, G and F"));
    }
    push(acks, Ack::Swept)?;
    // C again, after the sweep removed it: a new record and a new file.
    put(&site, acks, C, true)?;

    backup(dir, &site, acks, 2)?;

    site.close()?;
    push(acks, Ack::Closed)?;
    Ok(())
}

fn put(site: &Site, acks: &mut Acks<Ack>, i: usize, new: bool) -> Result<(), String> {
    push(acks, Ack::PutTry(i))?;
    let added = site
        .originals
        .put(&mut image(i).as_slice(), Some(7))
        .map_err(|e| format!("put {}: {e}", NAMES[i]))?;
    if added.new != new || added.original.key != key(i) {
        return Err(format!("put {}: {added:?}", NAMES[i]));
    }
    push(acks, Ack::Put(i))?;
    Ok(())
}

fn delete(site: &Site, acks: &mut Acks<Ack>, i: usize) -> Result<(), String> {
    push(acks, Ack::DeleteTry(i))?;
    if !site.originals.delete(&key(i)).map_err(text)? {
        return Err(format!("{} was not deleted", NAMES[i]));
    }
    push(acks, Ack::Deleted(i))?;
    Ok(())
}

fn run_workload(
    dir: &Path,
    acks: &mut Acks<Ack>,
    sealed: bool,
    passes: bool,
) -> Result<(), String> {
    let done = if passes {
        passes_workload(dir, acks, sealed)
    } else {
        workload(dir, acks, sealed)
    };
    match done {
        Err(e) if e == STOPPED => Ok(()),
        other => other,
    }
}

/// `dry --stop-after N`: the workload stops once it has pushed `N`, and the
/// check runs on what that left.
static STOP_AFTER: AtomicUsize = AtomicUsize::new(usize::MAX);
static PUSHED: AtomicUsize = AtomicUsize::new(0);
const STOPPED: &str = "stopped by --stop-after";

fn push(acks: &mut Acks<Ack>, ack: Ack) -> Result<(), String> {
    acks.push(ack);
    if PUSHED.fetch_add(1, Ordering::Relaxed) + 1 >= STOP_AFTER.load(Ordering::Relaxed) {
        return Err(STOPPED.to_owned());
    }
    Ok(())
}

/// What the backup's view of the site's files refuses, as a permission or
/// a bad sector would.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Refuse {
    Nothing,
    /// This file can't be read.
    Open(Name),
    /// The folder can't be listed.
    List,
}

/// The site's files as a backup pass reads them, through [`Refuse`].
struct Gate {
    inner: Arc<LocalFiles>,
    refuse: Refuse,
}

impl Objects for Gate {
    fn create(&self) -> Result<Box<dyn Pending>, BlobError> {
        Objects::create(&*self.inner)
    }

    fn open(&self, name: &Name) -> Result<Option<Box<dyn ReadSeek>>, BlobError> {
        if self.refuse == Refuse::Open(*name) {
            return Err(BlobError::Store(format!("{name}: permission denied")));
        }
        Objects::open(&*self.inner, name)
    }

    fn size(&self, name: &Name) -> Result<Option<u64>, BlobError> {
        Objects::size(&*self.inner, name)
    }

    fn touched(&self, name: &Name) -> Result<Option<SystemTime>, BlobError> {
        Objects::touched(&*self.inner, name)
    }

    fn touch(&self, name: &Name) -> Result<bool, BlobError> {
        Objects::touch(&*self.inner, name)
    }

    fn delete(&self, name: &Name) -> Result<(), BlobError> {
        Objects::delete(&*self.inner, name)
    }

    fn remove_untouched(&self, name: &Name, cutoff: SystemTime) -> Result<bool, BlobError> {
        Objects::remove_untouched(&*self.inner, name, cutoff)
    }

    fn list(&self) -> Result<Vec<Name>, BlobError> {
        if self.refuse == Refuse::List {
            return Err(BlobError::Store("the folder can't be read".to_owned()));
        }
        Objects::list(&*self.inner)
    }

    fn usage(&self) -> Result<BlobUsage, BlobError> {
        Objects::usage(&*self.inner)
    }

    fn sealed(&self) -> Result<bool, BlobError> {
        Objects::sealed(&*self.inner)
    }

    fn set_sealed(&self, sealed: bool) -> Result<(), BlobError> {
        Objects::set_sealed(&*self.inner, sealed)
    }
}

/// How a backup pass must end.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Expect {
    /// Finished whole.
    Whole,
    /// Ran to its end without some files, marked as ended.
    Ended,
    /// Not finished.
    Unfinished,
}

fn backup(dir: &Path, site: &Site, acks: &mut Acks<Ack>, n: u32) -> Result<(), String> {
    backup_as(dir, site, acks, n, Refuse::Nothing, Expect::Whole)
}

/// The site's status field `name`.
fn status(name: &str) -> u64 {
    wasp::backup::status_fields()
        .into_iter()
        .find(|(k, _)| *k == name)
        .map_or(0, |(_, v)| v)
}

/// One backup pass, the site's own (`back_up_once` in
/// crates/wasp/src/backup.rs, which the site's backups call): the folder
/// marked, the database, the records, the new files copied, each original
/// checked in the copy, the folder marked finished (or ended, naming what
/// it lacks), then the files gone from the site dropped from the copy and
/// old set-aside backups pruned. The files are read through `refuse`.
fn backup_as(
    dir: &Path,
    site: &Site,
    acks: &mut Acks<Ack>,
    n: u32,
    refuse: Refuse,
    expect: Expect,
) -> Result<(), String> {
    let to = dir.join("backup");
    let stores: OriginalStores = Arc::new(Mutex::new(vec![(
        "users".to_owned(),
        site.originals.clone(),
    )]));
    let files: Arc<dyn Objects> = match refuse {
        Refuse::Nothing => site.files.clone(),
        _ => Arc::new(Gate {
            inner: site.files.clone(),
            refuse,
        }),
    };
    let blobs: Blobs = vec![("users.originals".to_owned(), files)];
    push(acks, Ack::BackupTry(n))?;
    let pass = wasp::backup::back_up_once(&site.db, &to, None, &blobs, &stores);
    let failures = status("backup_failures");
    let running = to.join(wasp::backup::RUNNING).exists();
    let ended = to.join(wasp::backup::ENDED).exists();
    match expect {
        Expect::Whole => {
            pass.made.map_err(|e| format!("backup {n}: {e}"))?;
            if let Some((realm, why)) = pass.blobs.first() {
                return Err(format!("backup {n}: the files of {realm}: {why}"));
            }
            if !pass.finished || running || ended || failures != 0 {
                return Err(format!(
                    "backup {n} ran whole, and finished: {}, running mark: {running}, \
                     ended mark: {ended}, backup_failures: {failures}",
                    pass.finished
                ));
            }
            push(acks, Ack::Backup(n))?;
        }
        Expect::Ended => {
            let point = pass.point.map_err(|e| format!("backup {n}: {e}"))?;
            if pass.finished || running || !ended || failures == 0 {
                return Err(format!(
                    "backup {n} could not read one file, and finished: {}, running mark: \
                     {running}, ended mark: {ended}, backup_failures: {failures}",
                    pass.finished
                ));
            }
            if point.upto.is_some() || point.missing.is_empty() {
                return Err(format!(
                    "backup {n} could not read one file, and a restore goes to {point:?}"
                ));
            }
            push(acks, Ack::Ended(n))?;
        }
        Expect::Unfinished => {
            if pass.finished || !running || failures == 0 || pass.point.is_ok() {
                return Err(format!(
                    "backup {n} could not list the files, and finished: {}, running mark: \
                     {running}, backup_failures: {failures}, restore point: {:?}",
                    pass.finished, pass.point
                ));
            }
            push(acks, Ack::Unfinished(n))?;
        }
    }
    Ok(())
}

/// The backup passes workload: two originals and a backup; H, and a pass
/// that can't read H's file, so it runs to its end without it; a whole
/// pass; then three times the backup put aside and a pass that can't list
/// the files, so none finishes; and once more the backup put aside and a
/// whole pass, after which old set-aside backups are pruned. The one set
/// aside with a finished point must survive it all.
///
/// wasp puts a backup aside when the database's log has moved past it,
/// which a database this small never does, so the workload makes the same
/// moves itself: `nex` to `nex.<n>.old`, with its `nex.good` and
/// `nex.ended` beside it as `.old.good` and `.old.ended`.
fn passes_workload(dir: &Path, acks: &mut Acks<Ack>, sealed: bool) -> Result<(), String> {
    if sealed {
        new_secret(&dir.join("gate.key"))?;
    }
    let clock = Clock::default();
    let site = Site::open(dir, sealed, &clock)?;
    push(acks, Ack::Ready)?;
    put(&site, acks, A, true)?;
    put(&site, acks, B, true)?;
    backup(dir, &site, acks, 1)?;

    let before: HashSet<Name> = Objects::list(&*site.files)
        .map_err(text)?
        .into_iter()
        .collect();
    put(&site, acks, H, true)?;
    let new: Vec<Name> = Objects::list(&*site.files)
        .map_err(text)?
        .into_iter()
        .filter(|n| !before.contains(n))
        .collect();
    let [h] = new[..] else {
        return Err(format!("putting H added {} files", new.len()));
    };
    backup_as(dir, &site, acks, 2, Refuse::Open(h), Expect::Ended)?;
    backup(dir, &site, acks, 3)?;

    for n in 4..=6 {
        put_aside(dir, acks, n)?;
        backup_as(dir, &site, acks, n, Refuse::List, Expect::Unfinished)?;
    }
    put_aside(dir, acks, 7)?;
    backup(dir, &site, acks, 7)?;
    let to = dir.join("backup");
    let aside = set_aside_backups(&to);
    if !aside.iter().any(|p| p.with_extension("old.good").exists()) {
        return Err(format!(
            "after backup 7 the backups set aside are {aside:?}: the finished one is gone"
        ));
    }
    if aside.len() > 3 {
        return Err(format!(
            "after backup 7, {} backups are set aside",
            aside.len()
        ));
    }
    site.close()?;
    push(acks, Ack::Closed)?;
    Ok(())
}

/// Puts the backup aside before backup `n`, as wasp's `make` does when the
/// database's log has moved past it: `nex` first, then its marks.
fn put_aside(dir: &Path, acks: &mut Acks<Ack>, n: u32) -> Result<(), String> {
    let to = dir.join("backup");
    let old = to.join(format!("nex.{}.old", 1000 + n));
    push(acks, Ack::SetAside(n))?;
    std::fs::rename(to.join("nex"), &old).map_err(text)?;
    for (mark, beside) in [
        (wasp::backup::GOOD, "old.good"),
        (wasp::backup::ENDED, "old.ended"),
    ] {
        if to.join(mark).exists() {
            std::fs::rename(to.join(mark), old.with_extension(beside)).map_err(text)?;
        }
    }
    sync_dir(&to);
    Ok(())
}

/// The backups set aside in the backup folder `to` (`nex.<time>.old`),
/// newest first.
fn set_aside_backups(to: &Path) -> Vec<PathBuf> {
    let mut found: Vec<(u64, PathBuf)> = std::fs::read_dir(to)
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|e| {
            let name = e.file_name().into_string().ok()?;
            let at = name
                .strip_prefix("nex.")?
                .strip_suffix(".old")?
                .parse()
                .ok()?;
            Some((at, e.path()))
        })
        .collect();
    found.sort_by_key(|(at, _)| std::cmp::Reverse(*at));
    found.into_iter().map(|(_, p)| p).collect()
}

// ----- the check ---------------------------------------------------------------

/// What a record may be after the crash, as a set.
const ABSENT: u8 = 1;
const LIVE: u8 = 2;
const DELETED: u8 = 4;

fn states(set: u8) -> String {
    let mut out = Vec::new();
    for (bit, name) in [(ABSENT, "no record"), (LIVE, "kept"), (DELETED, "deleted")] {
        if set & bit != 0 {
            out.push(name);
        }
    }
    out.join(" or ")
}

/// What the acknowledgements allow for each original's record, and the
/// mark the crash came after.
struct Allowed {
    record: [u8; N],
    /// The put cut short by the crash, when there is one.
    putting: Option<usize>,
    /// Backups attempted, and the last one acknowledged as finished or
    /// ended.
    backup_tried: u32,
    backup_done: u32,
    /// What each original's record had to be when the last acknowledged
    /// backup began.
    at_backup: [u8; N],
}

fn allowed(acked: &[Ack]) -> Allowed {
    let mut record = [ABSENT; N];
    let (mut putting, mut backup_tried, mut backup_done) = (None, 0, 0);
    let (mut at_backup, mut at_try) = ([ABSENT; N], [ABSENT; N]);
    let mut sweeping = Vec::new();
    for ack in acked {
        match *ack {
            Ack::Ready
            | Ack::OrphanTry(_)
            | Ack::Orphan(_)
            | Ack::Closed
            | Ack::SetAside(_)
            | Ack::Unfinished(_) => {}
            Ack::PutTry(i) => {
                record[i] |= LIVE;
                putting = Some(i);
            }
            Ack::Put(i) => {
                record[i] = LIVE;
                putting = None;
            }
            Ack::DeleteTry(i) => record[i] |= DELETED,
            Ack::Deleted(i) => record[i] = DELETED,
            Ack::RestoreTry(i) => record[i] |= LIVE,
            Ack::Restored(i) => record[i] = LIVE,
            Ack::SweepTry => {
                sweeping = (0..N).filter(|&i| record[i] == DELETED).collect();
                for &i in &sweeping {
                    record[i] |= ABSENT;
                }
            }
            Ack::Swept => {
                for &i in &sweeping {
                    record[i] = ABSENT;
                }
            }
            Ack::BackupTry(n) => {
                backup_tried = n;
                at_try = record;
            }
            Ack::Backup(n) | Ack::Ended(n) => {
                backup_done = n;
                at_backup = at_try;
            }
        }
    }
    Allowed {
        record,
        putting,
        backup_tried,
        backup_done,
        at_backup,
    }
}

/// Checks run, by the last mark before the crash (and, inside a put, by
/// how far it got).
static PHASES: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

fn count(phase: String) {
    *PHASES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(phase)
        .or_default() += 1;
}

fn phase(acked: &[Ack]) -> String {
    match acked.last() {
        None => "before the site was open".to_owned(),
        Some(Ack::PutTry(i)) => format!("put {}", NAMES[*i]),
        Some(Ack::DeleteTry(i)) => format!("delete {}", NAMES[*i]),
        Some(Ack::RestoreTry(i)) => format!("restore {}", NAMES[*i]),
        Some(Ack::OrphanTry(i)) => format!("file {} with no record", NAMES[*i]),
        Some(Ack::SweepTry) => "the sweep".to_owned(),
        Some(Ack::BackupTry(n)) => format!("backup {n}"),
        Some(Ack::SetAside(n)) => format!("setting the backup aside before backup {n}"),
        Some(Ack::Closed) => "after close".to_owned(),
        Some(other) => format!("after {other:?}, before the next attempt"),
    }
}

/// One crash state. The site opens as wasp opens it at boot, and then:
///
/// - every original whose `put` returned is there, with its SHA-256, size
///   and type, unless a later delete, or the sweep of a deleted one, was
///   acknowledged (or attempted, which allows either);
/// - delete marks follow the same rule;
/// - a kept original reads back byte for byte, and a deleted one's file is
///   still there and right;
/// - `Originals::check` over every record finds nothing missing or damaged;
/// - every file under a final name is one of the originals put, whole;
/// - nothing is left in `tmp/` or set aside once the store is open;
/// - a backup the workload finished restores into a new folder, and every
///   record in it has its file, whole; a backup cut short does too, or is
///   not there at all (counted apart: see `backups_said`).
fn check(dir: &Path, acked: &[Ack], sealed: bool) -> Result<(), String> {
    let allowed = allowed(acked);
    let root = store_root(dir);
    let tmp_before = count_files(&root.join("tmp"));
    let clock = Clock::default();
    clock.set(DELETE_GRACE + ORPHAN_GRACE + Duration::from_secs(24 * 60 * 60));
    let site = Site::open(dir, sealed, &clock)?;
    let result = holds(&site, &allowed, tmp_before, acked);
    let closed = site.close();
    result?;
    closed?;
    match check_backup(dir, &allowed, sealed) {
        Ok(()) => Ok(()),
        Err(Backup::Acknowledged(why)) => Err(why),
        Err(Backup::CutShort(why)) => {
            BACKUPS_CUT_SHORT.fetch_add(1, Ordering::Relaxed);
            let mut first = FIRST_CUT_SHORT.lock().unwrap_or_else(|p| p.into_inner());
            if first.is_none() {
                *first = Some(format!("after {}: {why}", phase(acked)));
            }
            Ok(())
        }
    }
}

fn holds(site: &Site, allowed: &Allowed, tmp_before: usize, acked: &[Ack]) -> Result<(), String> {
    let o = &site.originals;
    let mut label = phase(acked);
    let all = o.records()?;
    for i in 0..N {
        let found = all.iter().find(|r| r.key == key(i)).cloned();
        let state = match &found {
            None => ABSENT,
            Some(r) if r.deleted_ms.is_none() => LIVE,
            Some(_) => DELETED,
        };
        if allowed.putting == Some(i) {
            let file = site.store.exists(&blob_id(i)).map_err(text)?;
            label.push_str(match (tmp_before > 0, file, found.is_some()) {
                (_, _, true) if file => ": file and record",
                (_, _, true) => ": a record and no file",
                (_, true, false) => ": file, no record",
                (true, false, false) => ": a temporary file only",
                (false, false, false) => ": nothing yet",
            });
        }
        if state & allowed.record[i] == 0 {
            return Err(format!(
                "original {}: {}, but the acknowledgements allow {}",
                NAMES[i],
                states(state),
                states(allowed.record[i])
            ));
        }
        let Some(record) = found else {
            continue;
        };
        whole_record(i, &record)?;
        if state == LIVE {
            match o.read(&key(i)) {
                Ok(Some((_, bytes))) if bytes == image(i) => {}
                Ok(Some(_)) => return Err(format!("original {} reads back other bytes", NAMES[i])),
                Ok(None) => return Err(format!("original {} does not read back", NAMES[i])),
                Err(e) => return Err(format!("original {}: {e}", NAMES[i])),
            }
        } else {
            o.verify_copy(site.files.clone(), &record)
                .map_err(|e| format!("deleted original {}: {e}", NAMES[i]))?;
        }
    }
    count(label);
    let checked = o.check(usize::MAX, None)?;
    if !checked.clean() {
        return Err(format!("the store's own check: {}", checked.line()));
    }
    // Every file under a final name is an original put, whole.
    let ids = site.store.list().map_err(text)?;
    let names = site.files.list().map_err(text)?;
    if ids.len() != names.len() {
        return Err(format!(
            "{} files under final names, of which {} open as blobs",
            names.len(),
            ids.len()
        ));
    }
    for id in &ids {
        let Some(i) = (0..N).find(|&i| blob_id(i) == *id) else {
            return Err(format!(
                "a file under a final name is no original put: {id}"
            ));
        };
        match blob::read_all(site.store.as_ref(), id) {
            Ok(Some(bytes)) if bytes == image(i) => {}
            Ok(Some(_)) => return Err(format!("the file of {} is not whole", NAMES[i])),
            Ok(None) => return Err(format!("the file of {} went while listed", NAMES[i])),
            Err(e) => return Err(format!("the file of {}: {e}", NAMES[i])),
        }
    }
    let root = site.files.root();
    let left = count_files(&root.join("tmp"));
    if left > 0 {
        return Err(format!(
            "{left} temporary files left after the store opened"
        ));
    }
    if let Some(aside) = set_aside(root) {
        return Err(format!(
            "a file still set aside after the store opened: {aside}"
        ));
    }
    Ok(())
}

/// The record of original `i` names its bytes: SHA-256, size, type, blob.
fn whole_record(i: usize, r: &Original) -> Result<(), String> {
    if r.bytes != image(i).len() as u64 || r.blob != blob_id(i) || r.kind != OriginalType::Jpeg {
        return Err(format!(
            "the record of {} does not name its bytes: {r:?}",
            NAMES[i]
        ));
    }
    Ok(())
}

fn count_files(dir: &Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |d| d.flatten().count())
}

/// A file set aside by a removal (`<name>.sweeping`), anywhere in the store.
fn set_aside(root: &Path) -> Option<String> {
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            let path = entry.path();
            if path.is_dir() {
                dirs.push(path);
            } else if path.extension().and_then(|e| e.to_str()) == Some("sweeping") {
                return Some(path.display().to_string());
            }
        }
    }
    None
}

// ----- the backup --------------------------------------------------------------

enum Backup {
    /// A backup the workload finished is not whole: a failure.
    Acknowledged(String),
    /// A backup cut short does not restore whole, and nothing marks it as
    /// not done.
    CutShort(String),
}

static BACKUPS_CUT_SHORT: AtomicUsize = AtomicUsize::new(0);
static FIRST_CUT_SHORT: Mutex<Option<String>> = Mutex::new(None);
static SCRATCH: AtomicUsize = AtomicUsize::new(0);

/// The backup folder as the state left it, restored into a new folder off
/// the device the way `wasp restore` does it:
///
/// - where the folder holds a database, the position the log cut's guard
///   compares with (`newest_position`) is the last commit it holds, and
///   never older than a finished or ended point it names;
/// - the folder restores to the point `restore_point` names, and every
///   record there has its file, whole, but the files that point says the
///   backup lacks;
/// - when the folder is refused (its newest backup cut short, and no point
///   left in it), a backup was finished before: the newest one set aside
///   beside it restores the same way.
///
/// In each, what the last finished backup held is there.
fn check_backup(dir: &Path, allowed: &Allowed, sealed: bool) -> Result<(), Backup> {
    if allowed.backup_tried == 0 {
        return Ok(());
    }
    let cut_short = allowed.backup_tried > allowed.backup_done;
    let fail = |why: String| {
        if cut_short {
            Backup::CutShort(why)
        } else {
            Backup::Acknowledged(why)
        }
    };
    let to = dir.join("backup");
    let secret = sealed.then(|| dir.join("gate.key"));
    let holds_db = to.join("nex").join("BACKUP").exists();
    if holds_db {
        log_cut_position(&to, secret.as_deref()).map_err(Backup::Acknowledged)?;
    }
    let refused = match wasp::backup::restore_point(&to) {
        Ok(point) if holds_db => {
            return restored(&to, &point, allowed, secret.as_deref(), sealed, &fail);
        }
        Ok(point) => format!("it holds no database, and its marks say {point:?}"),
        Err(e) => e,
    };
    if allowed.backup_done == 0 {
        // Nothing finished yet: plainly not done, where the folder says so.
        return if to.join(wasp::backup::RUNNING).exists() || !holds_db {
            Ok(())
        } else {
            Err(fail(format!("it does not restore: {refused}")))
        };
    }
    // A backup finished before: the newest one set aside with a finished
    // or ended point restores. Only while it is being put aside, its point
    // still in the folder, may it be one with no point of its own.
    let aside = set_aside_backups(&to);
    let marked = aside
        .iter()
        .find(|p| p.with_extension("old.good").exists() || p.with_extension("old.ended").exists());
    let moving = to.join(wasp::backup::GOOD).exists() || to.join(wasp::backup::ENDED).exists();
    let Some(old) = marked.or(if moving { aside.first() } else { None }) else {
        return Err(Backup::Acknowledged(format!(
            "backup {} finished, and no backup with a finished point is left to restore: \
             the folder refuses ({refused}), and those set aside are {aside:?}",
            allowed.backup_done
        )));
    };
    let point = RestorePoint {
        upto: None,
        cut_short: false,
        missing: Vec::new(),
        made_at: None,
    };
    restored(old, &point, allowed, secret.as_deref(), sealed, &|why| {
        Backup::Acknowledged(format!(
            "the backup folder refuses a restore ({refused}), and {} {why}",
            old.display()
        ))
    })
}

/// `wasp restore` of `backup` into a new folder off the device, and what it
/// holds checked against `point` and the last finished backup.
fn restored(
    backup: &Path,
    point: &RestorePoint,
    allowed: &Allowed,
    secret: Option<&Path>,
    sealed: bool,
    fail: &dyn Fn(String) -> Backup,
) -> Result<(), Backup> {
    let scratch = env::temp_dir().join(format!(
        "outage-wasp-restore-{}-{}",
        std::process::id(),
        SCRATCH.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&scratch);
    let result = (|| {
        wasp::backup::restore(backup, &scratch, secret)
            .map_err(|e| fail(format!("it does not restore: {e}")))?;
        // A restore with the secret given copies it into the new folder.
        let clock = Clock::default();
        let site = Site::open(&scratch, sealed, &clock)
            .map_err(|e| fail(format!("the restored site: {e}")))?;
        let records = site.originals.records().map_err(fail);
        let lacking: Vec<(String, String)> = match &records {
            Ok(records) => records
                .iter()
                .filter_map(|r| {
                    site.originals
                        .verify_copy(site.files.clone(), r)
                        .err()
                        .map(|why| (r.key.to_string(), why.to_string()))
                })
                .collect(),
            Err(_) => Vec::new(),
        };
        let closed = site.close();
        let records = records?;
        closed.map_err(fail)?;
        for (key, why) in &lacking {
            if !point.missing.contains(&format!("users.originals/{key}")) {
                return Err(fail(format!(
                    "restored, a record names a file it does not hold whole, and the \
                     backup does not say it lacks it: {why}"
                )));
            }
        }
        // wasp's own check of a backup agrees, and says what it lacks.
        let said = wasp::backup::verify(backup, secret).map_err(|e| {
            fail(format!(
                "it restores whole, and `wasp backup verify` refuses it: {e}"
            ))
        })?;
        if !point.missing.is_empty() && !said.contains("without") {
            return Err(fail(format!(
                "it lacks {:?}, and `wasp backup verify` says: {said}",
                point.missing
            )));
        }
        // What the last finished backup held, and nothing since changed.
        for i in 0..N {
            let then = allowed.at_backup[i];
            let now = allowed.record[i];
            if then & ABSENT == 0 && now & ABSENT == 0 && !records.iter().any(|r| r.key == key(i)) {
                return Err(Backup::Acknowledged(format!(
                    "backup {} held original {}, and {} no longer does",
                    allowed.backup_done,
                    NAMES[i],
                    backup.display()
                )));
            }
        }
        Ok(())
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

/// The position `wasp db log-cut` compares with is the last commit the
/// backup folder `to` holds, restored here apart, and no older than the
/// finished or ended point the folder names. A guard that can't read the
/// backup refuses the cut, which is safe only when the backup does not
/// restore either.
fn log_cut_position(to: &Path, secret: Option<&Path>) -> Result<(), String> {
    let said = wasp::backup::newest_position(to, secret);
    let last = last_commit(to, secret);
    let p = match (said, last) {
        (Ok(p), Ok(q)) if p == q => p,
        (Ok(p), Ok(q)) => {
            return Err(format!(
                "the log cut's guard reads commit {p}, and the backup holds commits up to {q}"
            ));
        }
        (Ok(p), Err(e)) => {
            return Err(format!(
                "the log cut's guard reads commit {p}, and the backup does not restore to its last commit: {e}"
            ));
        }
        (Err(e), Ok(q)) => {
            return Err(format!(
                "the backup holds commits up to {q}, and the log cut's guard fails: {e}"
            ));
        }
        (Err(_), Err(_)) => return Ok(()),
    };
    for mark in [wasp::backup::GOOD, wasp::backup::ENDED] {
        let named = std::fs::read_to_string(to.join(mark))
            .ok()
            .and_then(|t| t.lines().next()?.trim().parse::<u64>().ok());
        if let Some(at) = named
            && p < at
        {
            return Err(format!(
                "the log cut's guard reads commit {p}, older than the {mark} point {at}"
            ));
        }
    }
    Ok(())
}

/// The last commit of the database backup in `to`: restored to it in a new
/// folder off the device, opened, and its position read.
fn last_commit(to: &Path, secret: Option<&Path>) -> Result<u64, String> {
    let scratch = env::temp_dir().join(format!(
        "outage-wasp-last-{}-{}",
        std::process::id(),
        SCRATCH.fetch_add(1, Ordering::Relaxed)
    ));
    let _ = std::fs::remove_dir_all(&scratch);
    let result = (|| {
        std::fs::create_dir_all(&scratch).map_err(text)?;
        let key = match secret {
            Some(path) => {
                let master = wasp::secret::read(path)?;
                Some(wasp::secret::derive(&master, wasp::secret::DATABASE_KEY)?)
            }
            None => None,
        };
        wasp::nex::restore_at(&to.join("nex"), &scratch.join("nex"), None).map_err(text)?;
        let db = NexDb::open_keyed(&scratch.join("nex"), Duration::ZERO, key.as_deref())
            .map_err(text)?;
        let at = db.position();
        db.close(Duration::from_secs(30))
            .map_err(|held| format!("{held} handle(s) held"))?;
        Ok(at)
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    result
}

/// The count of crash states where a backup cut short did not restore
/// whole. Any is a failure of the run: the report says which, in the
/// `--failures` file when there is one.
fn backups_said(options: Option<&Options>) -> Result<(), String> {
    let n = BACKUPS_CUT_SHORT.load(Ordering::Relaxed);
    if n == 0 {
        println!("every backup, finished or cut short, restores whole or is not there");
        return Ok(());
    }
    let first = FIRST_CUT_SHORT
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .unwrap_or_default();
    let report = format!(
        "{n} crash states leave a backup cut short that does not restore whole; the first: {first}"
    );
    Err(match options {
        Some(options) => options.failed("backup cut short", &report),
        None => report,
    })
}

/// An error as text.
fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}
