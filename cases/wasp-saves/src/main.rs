//! The crash scenario of wasp's content saves with several writers at once,
//! run on outage's kernel backend.
//!
//! ```text
//! wasp-saves-case dry [--sealed] [--writers N | --child EXE [--acks N]] [DIR]
//! wasp-saves-case kernel --fs ext4|xfs --work DIR --mount DIR [--sealed]
//!                        [--writers N | --child EXE [--acks N]]
//!                        [--subsets N] [--block BYTES] [--second N] [--failures FILE]
//! wasp-saves-case record (the options of kernel, without --second) --out DIR
//! wasp-saves-case shard --index K --of N --from DIR (the options of kernel)
//! ```
//!
//! `dry` runs the workload in a plain directory and the check once on what
//! it left: no power cut.
//!
//! `kernel` runs the workload on a real file system over `dm-log-writes`
//! and the check on states a power cut could have left the device in:
//! after each logged entry, with up to `--subsets` subsets (default 32) of
//! the writes still in the device's cache, and with each write torn at a
//! block boundary. That is a sample of the states at each entry, not all
//! of them. Up to
//! `--second` more states (default 2000) come from a second power cut
//! during the writes the check itself does when it opens the database
//! again. It needs Linux, root or passwordless `sudo`, and the
//! `dm-log-writes` module.
//!
//! `--writers` (default 8, at least 2) writers save at once, each its own
//! posts, so the saves that arrive together are stored in one nex-db
//! commit. `--sealed` keys the database from a master secret made for the
//! run, as a site with one does.
//!
//! `--child EXE` writes with gateway-io's own test instead: `EXE` is the
//! `nex` test binary of the `wasp` crate, run as `kill_mid_batch_child`. It
//! saves from eight threads and prints each save once it returned; the
//! workload marks each line it reads and kills the child after `--acks`
//! (default 200) of them, with saves still under way.
//!
//! `record` and `shard` split one `kernel` run across jobs: `record` runs
//! the workload on the logged device and keeps the log in `DIR`, and each
//! of the N shards checks every N-th of its crash states, so that together
//! they check every state `kernel` would. With `shard`, `--child -` names
//! the child writer's check; the child itself does not run. See `shard.rs`.
//!
//! With `--failures FILE`, the report of a crash state that fails goes to
//! that file and only the fact is printed. The CI jobs encrypt the file.
//!
//! What is wasp's: `Content::save`, the way it gathers saves into one
//! commit, and its nex-db content store, all as a site runs them. The case
//! puts a thin layer over the store that only notes which saves each
//! shared commit holds, then hands the commit on unchanged. What is
//! outage's: the device, the marks, the states and the report. The folder's
//! README says what is covered and what is not.

use std::{
    collections::BTreeMap,
    env,
    fmt::Write as _,
    io::BufRead as _,
    path::{Path, PathBuf},
    process::{Command, ExitCode, Stdio},
    sync::{Arc, Barrier, Mutex, mpsc},
    time::{Duration, Instant},
};

use outage::{
    Acks, Budget, Outage,
    kernel::{FileSystem, Kernel},
};
use wasp::{
    content::{
        Content, ContentStore, Draft, Kind, Manifest, Meta, Publish, StoreChange, StoreError,
        Stored,
    },
    nex::{NexDb, NexStore},
};
use wasp_core::provider::{Provider, ProviderError};

mod shard;

const USAGE: &str =
    "usage: wasp-saves-case dry [--sealed] [--writers N | --child EXE [--acks N]] [DIR]
       wasp-saves-case kernel --fs ext4|xfs --work DIR --mount DIR [--sealed] \
[--writers N | --child EXE [--acks N]] [--subsets N] [--block BYTES] [--second N] [--failures FILE]
       wasp-saves-case record (the options of kernel) --out DIR
       wasp-saves-case shard --index K --of N --from DIR (the options of kernel)";

/// Who writes: the case's own threads, or gateway-io's test as a child
/// process.
#[derive(Clone)]
enum Writer {
    Threads(usize),
    Child { exe: PathBuf, acks: usize },
}

impl Writer {
    /// From `--writers`, `--child` and `--acks`.
    fn from(
        writers: Option<usize>,
        child: Option<String>,
        acks: Option<usize>,
    ) -> Result<Self, String> {
        match (writers, child) {
            (Some(_), Some(_)) => Err("--writers or --child, not both".to_owned()),
            (_, Some(exe)) => Ok(Writer::Child {
                exe: exe.into(),
                acks: acks.unwrap_or(200),
            }),
            (writers, None) => match writers.unwrap_or(8) {
                0 | 1 => Err("--writers: at least 2".to_owned()),
                n => Ok(Writer::Threads(n)),
            },
        }
    }

    fn label(&self) -> String {
        match self {
            Writer::Threads(n) => format!("{n} writers"),
            Writer::Child { acks, .. } => {
                format!("gateway-io's kill_mid_batch_child, killed after {acks} saves")
            }
        }
    }
}

fn run_workload(
    dir: &Path,
    acks: &mut Acks<Ack>,
    sealed: bool,
    writer: &Writer,
) -> Result<(), String> {
    match writer {
        Writer::Threads(n) => workload(dir, acks, sealed, *n),
        Writer::Child { exe, acks: stop } => child_workload(dir, acks, sealed, exe, *stop),
    }
}

fn run_check(dir: &Path, acked: &[Ack], sealed: bool, writer: &Writer) -> Result<(), String> {
    match writer {
        Writer::Threads(n) => check(dir, acked, sealed, *n),
        Writer::Child { .. } => child_check(dir, acked, sealed),
    }
}

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let outcome = match args.first().map(String::as_str) {
        Some("dry") => dry(&args[1..]),
        Some("kernel") => Options::parse(&args[1..]).and_then(|o| kernel(&o)),
        Some("record") => Options::parse(&args[1..]).and_then(|o| shard::record(&o)),
        Some("shard") => Options::parse(&args[1..]).and_then(|o| shard::shard(&o)),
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
    let mut sealed = false;
    let (mut writers, mut child, mut stop) = (None, None, None);
    let mut dir = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        let mut value = || args.next().ok_or(format!("{arg} needs a value"));
        match arg.as_str() {
            "--sealed" => sealed = true,
            "--writers" => writers = Some(value()?.parse().map_err(text)?),
            "--child" => child = Some(value()?.clone()),
            "--acks" => stop = Some(value()?.parse().map_err(text)?),
            other => dir = Some(PathBuf::from(other)),
        }
    }
    let writer = Writer::from(writers, child, stop)?;
    let (dir, ours) = match dir {
        Some(dir) => (dir, false),
        None => (
            env::temp_dir().join(format!("outage-wasp-saves-{}", std::process::id())),
            true,
        ),
    };
    let result = outage::dry_run(
        &dir,
        |dir: &Path, acks: &mut Acks<Ack>| run_workload(dir, acks, sealed, &writer),
        |dir: &Path, acked: &[Ack]| run_check(dir, acked, sealed, &writer),
    );
    if ours {
        let _ = std::fs::remove_dir_all(&dir);
    }
    let pushed = result.map_err(text)?;
    println!(
        "no power cut ({}, {}): the workload pushed {pushed} acknowledgements \
         and attempts, and the check accepts what it left",
        if sealed { "sealed" } else { "plain" },
        writer.label()
    );
    if let Writer::Threads(_) = writer {
        println!("{}", batches_said());
    }
    Ok(())
}

/// What `kernel` was asked for.
struct Options {
    fs: FileSystem,
    work: PathBuf,
    mount: PathBuf,
    sealed: bool,
    writer: Writer,
    subsets: usize,
    block: u64,
    second: usize,
    failures: Option<String>,
    /// `record`: where the log goes.
    out: Option<PathBuf>,
    /// `shard`: where the recorded log is, and which share to check.
    from: Option<PathBuf>,
    index: Option<usize>,
    of: Option<usize>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let (mut fs, mut work, mut mount, mut failures) = (None, None, None, None);
        let (mut subsets, mut block, mut second, mut sealed) = (32usize, 4096u64, 2000usize, false);
        let (mut writers, mut child, mut stop) = (None, None, None);
        let (mut out, mut from, mut index, mut of) = (None, None, None, None);
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or(format!("{arg} needs a value"));
            match arg.as_str() {
                "--fs" => fs = Some(value()?.clone()),
                "--work" => work = Some(value()?.clone()),
                "--mount" => mount = Some(value()?.clone()),
                "--sealed" => sealed = true,
                "--writers" => writers = Some(value()?.parse().map_err(text)?),
                "--child" => child = Some(value()?.clone()),
                "--acks" => stop = Some(value()?.parse().map_err(text)?),
                "--subsets" => subsets = value()?.parse().map_err(text)?,
                "--block" => block = value()?.parse().map_err(text)?,
                "--second" => second = value()?.parse().map_err(text)?,
                "--failures" => failures = Some(value()?.clone()),
                "--out" => out = Some(PathBuf::from(value()?)),
                "--from" => from = Some(PathBuf::from(value()?)),
                "--index" => index = Some(value()?.parse().map_err(text)?),
                "--of" => of = Some(value()?.parse().map_err(text)?),
                other => return Err(format!("unknown argument {other}\n{USAGE}")),
            }
        }
        let writer = Writer::from(writers, child, stop)?;
        Ok(Self {
            fs: match fs.as_deref() {
                Some("ext4") => FileSystem::Ext4,
                Some("xfs") => FileSystem::Xfs,
                other => return Err(format!("--fs ext4|xfs, not {other:?}")),
            },
            work: work.ok_or("--work DIR is missing")?.into(),
            mount: mount.ok_or("--mount DIR is missing")?.into(),
            sealed,
            writer,
            subsets,
            block,
            second,
            failures,
            out,
            from,
            index,
            of,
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
    let (sealed, writer) = (options.sealed, &options.writer);
    let result = outage.run(
        |dir: &Path, acks: &mut Acks<Ack>| run_workload(dir, acks, sealed, writer),
        |dir: &Path, acked: &[Ack]| run_check(dir, acked, sealed, writer),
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
        writer.label()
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
    if let Writer::Threads(_) = writer {
        println!("{}", batches_said());
    }
    println!("checks run, by where the crash fell:");
    for (phase, n) in PHASES.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        println!("  {n:>7}  {phase}");
    }
    Ok(())
}

// ----- the workload ------------------------------------------------------------

/// Saves per writer.
const ROUNDS: usize = 6;

/// The posts a writer keeps, by number: `w<writer>-a` and so on.
const SLUGS: [&str; 4] = ["a", "b", "c", "d"];

/// The date every post carries.
const DATE: &str = "2026-12-22";

fn slug(w: usize, s: usize) -> String {
    format!("w{w}-{}", SLUGS[s])
}

/// The post save `r` writes, and the one it replaces: the same post for an
/// edit, another for a rename.
fn target(r: usize) -> (usize, Option<usize>) {
    match r {
        0 => (0, None),
        1 => (1, None),
        2 => (0, Some(0)),
        3 => (2, Some(1)),
        4 => (3, None),
        _ => (3, Some(3)),
    }
}

/// What save `r` leaves in a writer's posts: each post it changes, with
/// the save whose text it then holds, or `None` when it is gone. Save 3
/// renames `b` to `c`: in the store that is two changes, and both are one
/// save.
fn effects(r: usize) -> &'static [(usize, Option<usize>)] {
    match r {
        0 => &[(0, Some(0))],
        1 => &[(1, Some(1))],
        2 => &[(0, Some(2))],
        3 => &[(2, Some(3)), (1, None)],
        4 => &[(3, Some(4))],
        _ => &[(3, Some(5))],
    }
}

/// A writer's posts once saves `0..=last` are stored.
fn through(last: Option<usize>) -> [Option<usize>; 4] {
    let mut posts = [None; 4];
    for r in 0..last.map_or(0, |l| l + 1) {
        for &(s, v) in effects(r) {
            posts[s] = v;
        }
    }
    posts
}

fn title(w: usize, r: usize) -> String {
    format!("w{w} r{r}")
}

/// The writer and save a title names.
fn named(title: &str) -> Option<(usize, usize)> {
    let (w, r) = title.strip_prefix('w')?.split_once(" r")?;
    Some((w.parse().ok()?, r.parse().ok()?))
}

fn summary(w: usize, r: usize) -> String {
    format!("Save {r} of writer {w}.")
}

/// How long save `r`'s body is: a few kilobytes, and for save 4 one large
/// enough that a commit spans many blocks.
fn size(w: usize, r: usize) -> usize {
    match r {
        4 if w % 2 == 0 => 200_000,
        4 => 60_000,
        _ => 1_500 + 2_700 * ((w * 7 + r * 3) % 9),
    }
}

/// Save `r`'s body: lines that name the save, in paragraphs.
fn body(w: usize, r: usize) -> String {
    let n = size(w, r);
    let mut s = String::with_capacity(n + 64);
    let mut line = 0usize;
    while s.len() < n {
        let _ = write!(s, "Writer {w}, save {r}, line {line}.");
        line += 1;
        s.push_str(if line % 8 == 0 { "\n\n" } else { "\n" });
    }
    s.truncate(n);
    s
}

/// What the store must hold for save `r` of writer `w`, field by field.
fn expected(w: usize, r: usize) -> Stored {
    Stored {
        kind: "post".to_owned(),
        slug: slug(w, target(r).0),
        title: title(w, r),
        summary: summary(w, r),
        body: body(w, r),
        date: DATE.to_owned(),
        meta: Meta::default(),
        fields: Vec::new(),
        publish: Publish::default(),
    }
}

/// What the workload tells the check. An attempt is pushed before a change
/// a power cut may leave done or not done; the acknowledgement after it
/// says the call returned.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ack {
    /// The database is open and the content loaded.
    Ready,
    /// Writer `w` is about to make save `r`.
    SaveTry { w: usize, r: usize },
    /// Save `r` of writer `w` returned `Ok`: it is stored.
    Saved { w: usize, r: usize },
    /// Commit `n`, holding these saves (writer, save), is about to start.
    BatchTry {
        n: usize,
        saves: Vec<(usize, usize)>,
    },
    /// Commit `n` returned `Ok`: every save in it is stored.
    Batch { n: usize },
    /// The child printed that a save of its post `slug` returned: the
    /// first save (`One`), the edit (`Two`), or the rename (`Moved`).
    Child { save: Version, slug: String },
    /// The child was killed.
    Killed,
    /// The database is closed.
    Closed,
}

/// Opens the database in `dir/nex`, keyed from `dir/gate.key` when sealed.
fn open_db(dir: &Path, sealed: bool) -> Result<NexDb, String> {
    let key = if sealed {
        let master = wasp::secret::read(&dir.join("gate.key"))?;
        Some(wasp::secret::derive(&master, wasp::secret::DATABASE_KEY)?)
    } else {
        None
    };
    NexDb::open_keyed(&dir.join("nex"), Duration::ZERO, key.as_deref())
        .map_err(|e| format!("the database does not open: {e}"))
}

fn close_db(db: NexDb) -> Result<(), String> {
    db.close(Duration::from_secs(30))
        .map_err(|held| format!("the database did not close: {held} handle(s) held"))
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
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && let Ok(d) = std::fs::File::open(parent)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

/// A message to the thread that holds the acknowledgements.
enum Msg {
    /// Push this, then answer.
    Mark(Ack, mpsc::SyncSender<()>),
    /// A writer is finished.
    Done,
}

/// The way to the acknowledgements from any thread: a mark is in the log
/// before `push` returns.
#[derive(Clone)]
struct Marks(mpsc::Sender<Msg>);

impl Marks {
    fn push(&self, ack: Ack) -> Result<(), String> {
        let (tx, rx) = mpsc::sync_channel(1);
        self.0
            .send(Msg::Mark(ack, tx))
            .map_err(|_| "the marks are closed".to_owned())?;
        rx.recv().map_err(|_| "the mark was not made".to_owned())
    }
}

/// Tells the mark thread a writer is finished, however it finished.
struct Finished(Marks);

impl Drop for Finished {
    fn drop(&mut self) {
        let _ = self.0.0.send(Msg::Done);
    }
}

/// The batch commits the workload saw: their sizes, and a
/// commit that failed, if one did.
#[derive(Default)]
struct Seen {
    sizes: Vec<usize>,
    failed: Option<String>,
}

static SEEN: Mutex<Seen> = Mutex::new(Seen {
    sizes: Vec::new(),
    failed: None,
});

fn batches_said() -> String {
    let seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
    let mut by_size: BTreeMap<usize, usize> = BTreeMap::new();
    for &k in &seen.sizes {
        *by_size.entry(k).or_default() += 1;
    }
    let sizes: Vec<String> = by_size
        .iter()
        .map(|(k, n)| format!("{n} holding {k}"))
        .collect();
    format!(
        "batch commits in the workload, by saves held: {} ({})",
        seen.sizes.len(),
        if sizes.is_empty() {
            "none".to_owned()
        } else {
            sizes.join(", ")
        }
    )
}

/// wasp's nex-db content store, unchanged, with each batch commit
/// noted: which saves it holds before it starts, and that it
/// returned.
struct Watched {
    inner: NexStore,
    marks: Marks,
}

impl Provider for Watched {
    fn name(&self) -> &str {
        self.inner.name()
    }
    fn flush(&self) -> Result<(), ProviderError> {
        self.inner.flush()
    }
    fn healthy(&self) -> bool {
        self.inner.healthy()
    }
}

impl ContentStore for Watched {
    fn load(&self) -> Result<Vec<Stored>, StoreError> {
        self.inner.load()
    }
    fn put(&self, entry: &Stored) -> Result<(), StoreError> {
        self.inner.put(entry)
    }
    fn remove(&self, slug: &str) -> Result<bool, StoreError> {
        self.inner.remove(slug)
    }
    fn apply_all(&self, changes: &[StoreChange<'_>]) -> Option<Result<(), StoreError>> {
        let saves: Vec<(usize, usize)> = changes
            .iter()
            .filter_map(|c| match c {
                StoreChange::Put(s) => named(&s.title),
                StoreChange::Remove(_) => None,
            })
            .collect();
        let n = {
            let mut seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
            seen.sizes.push(saves.len());
            seen.sizes.len()
        };
        let k = saves.len();
        if self.marks.push(Ack::BatchTry { n, saves }).is_err() {
            return Some(Err(StoreError::other("the mark was not made")));
        }
        let result = self.inner.apply_all(changes);
        match &result {
            Some(Ok(())) => {
                if self.marks.push(Ack::Batch { n }).is_err() {
                    return Some(Err(StoreError::other("the mark was not made")));
                }
            }
            // wasp then stores the saves one at a time, which this case does
            // not model: the workload fails instead.
            other => {
                let mut seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
                seen.failed
                    .get_or_insert(format!("commit {n} of {k} saves: {other:?}"));
            }
        }
        result
    }
}

/// `writers` writers at once, each making its six saves in step with the
/// others: a new post, another, an edit of the first, a rename of the
/// second, a large post, an edit of it. Every save of a round is marked as
/// tried before any of them starts, so they reach wasp together and share
/// commits.
fn workload(dir: &Path, acks: &mut Acks<Ack>, sealed: bool, writers: usize) -> Result<(), String> {
    *SEEN.lock().unwrap_or_else(|p| p.into_inner()) = Seen::default();
    if sealed {
        new_secret(&dir.join("gate.key"))?;
    }
    let db = open_db(dir, sealed)?;
    let (tx, rx) = mpsc::channel::<Msg>();
    let marks = Marks(tx);
    let store: Arc<dyn ContentStore> = Arc::new(Watched {
        inner: NexStore::new(db.clone()),
        marks: marks.clone(),
    });
    let content = Content::new(Manifest::open(store, "", false).map_err(text)?);
    shard::push(acks, Ack::Ready);

    let start = Barrier::new(writers);
    let outcomes: Vec<Result<(), String>> = std::thread::scope(|scope| {
        let handles: Vec<_> = (0..writers)
            .map(|w| {
                let (content, start, finished) = (&content, &start, Finished(marks.clone()));
                scope.spawn(move || writer(w, content, &finished.0, start))
            })
            .collect();
        let mut done = 0;
        while done < writers {
            match rx.recv() {
                Ok(Msg::Mark(ack, answer)) => {
                    shard::push(acks, ack);
                    let _ = answer.send(());
                }
                Ok(Msg::Done) => done += 1,
                Err(_) => break,
            }
        }
        handles
            .into_iter()
            .map(|h| {
                h.join()
                    .unwrap_or_else(|_| Err("a writer panicked".to_owned()))
            })
            .collect()
    });
    drop(content);
    for outcome in outcomes {
        outcome?;
    }
    {
        let seen = SEEN.lock().unwrap_or_else(|p| p.into_inner());
        if let Some(failed) = &seen.failed {
            return Err(format!("a shared commit failed: {failed}"));
        }
        if seen.sizes.iter().all(|&k| k < 2) {
            return Err("no two saves shared a commit: the case tested nothing".to_owned());
        }
    }
    close_db(db)?;
    shard::push(acks, Ack::Closed);
    Ok(())
}

/// One writer's six saves. A writer whose save failed still meets the
/// others at each round, so none waits for it without end.
fn writer(w: usize, content: &Content, marks: &Marks, start: &Barrier) -> Result<(), String> {
    let mut failed = None;
    for r in 0..ROUNDS {
        if failed.is_none()
            && let Err(e) = marks.push(Ack::SaveTry { w, r })
        {
            failed = Some(e);
        }
        start.wait();
        if failed.is_some() {
            continue;
        }
        let (s, replaces) = target(r);
        let (slug, old) = (slug(w, s), replaces.map(|o| slug(w, o)));
        let (title, summary, body) = (title(w, r), summary(w, r), body(w, r));
        let draft = Draft {
            kind: Kind::Post,
            slug: &slug,
            title: &title,
            summary: &summary,
            body: &body,
            date: DATE,
            meta: Meta::default(),
            fields: Vec::new(),
            publish: Publish::default(),
        };
        match content.save(&draft, old.as_deref()) {
            Ok(()) => {
                if let Err(e) = marks.push(Ack::Saved { w, r }) {
                    failed = Some(e);
                }
            }
            Err(e) => failed = Some(format!("writer {w}, save {r}: {e:?}")),
        }
    }
    failed.map_or(Ok(()), Err)
}

// ----- the check ---------------------------------------------------------------

/// What the acknowledgements say about each writer and each shared commit.
struct Model {
    /// Each writer's last save that returned.
    acked: Vec<Option<usize>>,
    /// Each writer's save tried and not returned: a writer makes one at a
    /// time.
    in_flight: Vec<Option<usize>>,
    /// Each shared commit, in order.
    batches: Vec<Shared>,
}

/// A batch commit.
struct Shared {
    n: usize,
    /// Its saves: (writer, save).
    saves: Vec<(usize, usize)>,
    /// It returned.
    done: bool,
}

fn model(acked: &[Ack], writers: usize) -> Model {
    let mut m = Model {
        acked: vec![None; writers],
        in_flight: vec![None; writers],
        batches: Vec::new(),
    };
    for ack in acked {
        match ack {
            Ack::SaveTry { w, r } => m.in_flight[*w] = Some(*r),
            Ack::Saved { w, r } => {
                m.acked[*w] = Some(*r);
                m.in_flight[*w] = None;
            }
            Ack::BatchTry { n, saves } => m.batches.push(Shared {
                n: *n,
                saves: saves.clone(),
                done: false,
            }),
            Ack::Batch { n } => {
                if let Some(b) = m.batches.iter_mut().find(|b| b.n == *n) {
                    b.done = true;
                }
            }
            Ack::Ready | Ack::Closed | Ack::Child { .. } | Ack::Killed => {}
        }
    }
    m
}

static PHASES: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

fn count(phase: String) {
    *PHASES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(phase)
        .or_default() += 1;
}

/// Where the crash fell, by the last mark before it.
fn phase(acked: &[Ack], m: &Model, applied: &[bool]) -> String {
    let open = m.batches.iter().rev().find(|b| !b.done);
    match acked.last() {
        None => "before the database was open".to_owned(),
        Some(Ack::Ready) => "open, no save yet".to_owned(),
        Some(Ack::BatchTry { saves, .. }) => {
            let there = open
                .and_then(|b| b.saves.first())
                .is_some_and(|&(w, _)| applied[w]);
            format!(
                "inside a commit of {} saves, {}",
                saves.len(),
                if there { "all there" } else { "none there" }
            )
        }
        Some(Ack::Batch { .. }) => "a shared commit returned, its saves not all told".to_owned(),
        Some(Ack::SaveTry { r, .. }) => format!("save {r} tried, not stored by a shared commit"),
        Some(Ack::Saved { r, .. }) => format!("after a save {r} returned"),
        Some(Ack::Closed) => "after close".to_owned(),
        Some(Ack::Child { .. } | Ack::Killed) => "not this writer's".to_owned(),
    }
}

fn check(dir: &Path, acked: &[Ack], sealed: bool, writers: usize) -> Result<(), String> {
    let m = model(acked, writers);
    let db = open_db(dir, sealed)?;
    let outcome = holds(&db, acked, &m, writers);
    close_db(db)?;
    outcome
}

/// A writer's posts as the store holds them, each checked whole.
fn posts(stored: &[Stored], writers: usize) -> Result<Vec<[Option<usize>; 4]>, String> {
    let mut posts = vec![[None; 4]; writers];
    for s in stored {
        let place = s.slug.strip_prefix('w').and_then(|rest| {
            let (w, name) = rest.split_once('-')?;
            Some((
                w.parse::<usize>().ok()?,
                SLUGS.iter().position(|n| *n == name)?,
            ))
        });
        let Some((w, p)) = place.filter(|(w, _)| *w < writers) else {
            if s.slug == "after" {
                continue;
            }
            return Err(format!(
                "the store holds a post no writer made: {:?}",
                s.slug
            ));
        };
        let Some((sw, r)) = named(&s.title).filter(|(sw, r)| *sw == w && *r < ROUNDS) else {
            return Err(format!(
                "post {} holds a title no save of its writer gave: {:?}",
                s.slug, s.title
            ));
        };
        let want = expected(sw, r);
        if target(r).0 != p {
            return Err(format!(
                "post {} holds save {r}, which went to another post",
                s.slug
            ));
        }
        let whole = s.kind == want.kind
            && s.title == want.title
            && s.summary == want.summary
            && s.body == want.body
            && s.date == want.date
            && s.fields.is_empty()
            && !s.publish.draft;
        if !whole {
            return Err(format!(
                "post {} is only part of save {r}: kind {:?}, summary {:?}, body {} bytes \
                 (wanted {}), same body {}, date {:?}, fields {:?}, draft {}",
                s.slug,
                s.kind,
                s.summary,
                s.body.len(),
                want.body.len(),
                s.body == want.body,
                s.date,
                s.fields,
                s.publish.draft
            ));
        }
        posts[w][p] = Some(r);
    }
    Ok(posts)
}

fn holds(db: &NexDb, acked: &[Ack], m: &Model, writers: usize) -> Result<(), String> {
    let store = NexStore::new(db.clone());
    let stored = store
        .load()
        .map_err(|e| format!("the content does not load: {e:?}"))?;
    let posts = posts(&stored, writers)?;

    // Every save that returned is there whole; the one a writer had under
    // way is there whole or not at all.
    let mut applied = vec![false; writers];
    for w in 0..writers {
        let before = through(m.acked[w]);
        if posts[w] == before {
            continue;
        }
        if let Some(f) = m.in_flight[w]
            && posts[w] == through(Some(f))
        {
            applied[w] = true;
            continue;
        }
        return Err(format!(
            "writer {w}: the store holds {:?} (save per post a, b, c, d), but the saves \
             that returned leave {:?}{}",
            posts[w],
            before,
            match m.in_flight[w] {
                Some(f) => format!(" and with save {f}, under way, {:?}", through(Some(f))),
                None => String::new(),
            }
        ));
    }

    // A shared commit is all there or none of it is, and all of it once
    // it returned.
    let there = |&(w, r): &(usize, usize)| m.acked[w].is_some_and(|a| a >= r) || applied[w];
    for Shared { n, saves, done } in &m.batches {
        let present: Vec<bool> = saves.iter().map(there).collect();
        if *done && present.iter().any(|p| !p) {
            return Err(format!(
                "commit {n} returned, yet of its saves {saves:?} these are there: {present:?}"
            ));
        }
        if present.iter().any(|p| *p) && present.iter().any(|p| !p) {
            return Err(format!(
                "commit {n} is there in part: of its saves {saves:?} these are there: {present:?}"
            ));
        }
    }
    count(phase(acked, m, &applied));
    saves_again(store)
}

/// The site opens on what is there and takes another save.
fn saves_again(store: NexStore) -> Result<(), String> {
    let manifest = Manifest::open(Arc::new(store), "", false)
        .map_err(|e| format!("the site does not open on what is there: {e:?}"))?;
    let content = Content::new(manifest);
    let draft = Draft {
        kind: Kind::Post,
        slug: "after",
        title: "After",
        summary: "",
        body: "A save after the crash.",
        date: DATE,
        meta: Meta::default(),
        fields: Vec::new(),
        publish: Publish::default(),
    };
    content
        .save(&draft, Some("after"))
        .map_err(|e| format!("a save after the crash fails: {e:?}"))?;
    Ok(())
}

// ----- gateway-io's test as the writer ----------------------------------------

/// How long the child may take to print the saves it is waited for.
const CHILD_TIME: Duration = Duration::from_secs(300);

/// Runs gateway-io's `kill_mid_batch_child` on the database in `dir/nex`,
/// marks each save it prints as returned, and kills it after `stop` of
/// them, with saves still under way: no close, no flush.
fn child_workload(
    dir: &Path,
    acks: &mut Acks<Ack>,
    sealed: bool,
    exe: &Path,
    stop: usize,
) -> Result<(), String> {
    if sealed {
        // The child keys its database from `gate.key` beside it.
        new_secret(&dir.join("gate.key"))?;
    }
    // Before the child makes the database: a crash while it does must
    // leave one that opens.
    shard::push(acks, Ack::Ready);
    let mut child = Command::new(exe)
        .args([
            "kill_mid_batch_child",
            "--exact",
            "--nocapture",
            "--test-threads=1",
        ])
        .env("WASP_KILL_CHILD_DIR", dir.join("nex"))
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .map_err(|e| format!("{}: {e}", exe.display()))?;
    let stdout = child.stdout.take().ok_or("the child has no output")?;
    let (tx, rx) = mpsc::channel::<String>();
    let reader = std::thread::spawn(move || {
        for line in std::io::BufReader::new(stdout).lines() {
            let Ok(line) = line else { break };
            if tx.send(line).is_err() {
                break;
            }
        }
    });
    let until = Instant::now() + CHILD_TIME;
    let mut seen = 0;
    let outcome = loop {
        if seen >= stop {
            break Ok(());
        }
        match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(line) => {
                let Some(rest) = line.strip_prefix("acked ") else {
                    continue;
                };
                let words: Vec<&str> = rest.split(' ').collect();
                let save = match words[..] {
                    ["1", slug] if child_post(slug).is_some() => Some((Version::One, slug)),
                    ["2", slug] if child_post(slug).is_some() => Some((Version::Two, slug)),
                    ["3", old, new]
                        if child_post(old).is_some()
                            && new.strip_prefix('r') == old.strip_prefix('c') =>
                    {
                        Some((Version::Moved, old))
                    }
                    _ => None,
                };
                let Some((save, slug)) = save else {
                    break Err(format!("the child printed {line:?}"));
                };
                let ack = Ack::Child {
                    save,
                    slug: slug.to_owned(),
                };
                shard::push(acks, ack);
                seen += 1;
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                break Err(format!(
                    "the child printed {seen} saves in {} s, not {stop}",
                    CHILD_TIME.as_secs()
                ));
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                break Err(format!("the child ended after {seen} saves"));
            }
        }
    };
    let _ = child.kill();
    let _ = child.wait();
    drop(rx);
    let _ = reader.join();
    outcome?;
    shard::push(acks, Ack::Killed);
    Ok(())
}

/// The child's post `c<thread>-<k>`.
fn child_post(slug: &str) -> Option<(usize, usize)> {
    let (t, k) = slug.strip_prefix('c')?.split_once('-')?;
    Some((t.parse().ok()?, k.parse().ok()?))
}

/// What a post of the child holds: its first save, its edit, or the
/// renamed post.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Version {
    One,
    Two,
    Moved,
}

/// The saves the child makes of its post `k`, in order: the first save,
/// the edit for every even `k`, and the rename to `r<thread>-<k>` when
/// `k % 3 == 1`.
fn child_saves(k: usize) -> impl Iterator<Item = Version> {
    std::iter::once(Version::One)
        .chain((k % 2 == 0).then_some(Version::Two))
        .chain((k % 3 == 1).then_some(Version::Moved))
}

fn child_check(dir: &Path, acked: &[Ack], sealed: bool) -> Result<(), String> {
    let db = open_db(dir, sealed)?;
    let outcome = child_holds(&db, acked);
    close_db(db)?;
    outcome
}

/// What gateway-io's own test checks after a kill, and what follows from
/// each thread saving one post at a time: a post is one save whole, never
/// a mix; a renamed post is under its new slug or its old one, never
/// both; and each thread's posts are what the first `n` of its saves
/// leave, for an `n` no smaller than the saves it printed. A save there
/// but never printed is allowed: the cut can fall between the commit and
/// the print.
fn child_holds(db: &NexDb, acked: &[Ack]) -> Result<(), String> {
    let store = NexStore::new(db.clone());
    let stored = store
        .load()
        .map_err(|e| format!("the content does not load: {e:?}"))?;
    // thread -> k -> what its post holds.
    let mut held: BTreeMap<usize, BTreeMap<usize, Version>> = BTreeMap::new();
    for s in &stored {
        if s.slug == "after" {
            continue;
        }
        let slug = &s.slug;
        let is = |title: &str, body: &str| s.title == title && s.body == body;
        let found = if let Some(at) = child_post(slug) {
            if is(&format!("One {slug}"), &format!("Body one {slug}")) {
                Some((at, Version::One))
            } else if is(&format!("Two {slug}"), &format!("Body two {slug}")) {
                Some((at, Version::Two))
            } else {
                None
            }
        } else if let Some(at) = child_post(&format!("c{}", slug.strip_prefix('r').unwrap_or(""))) {
            is(&format!("Moved {slug}"), &format!("Body moved {slug}"))
                .then_some((at, Version::Moved))
        } else {
            return Err(format!(
                "the store holds a post the child never made: {slug:?}"
            ));
        };
        let Some(((t, k), version)) = found else {
            return Err(format!(
                "post {slug} is part of a save: title {:?}, body {:?}",
                s.title,
                s.body.get(..s.body.len().min(64))
            ));
        };
        if held.entry(t).or_default().insert(k, version).is_some() {
            return Err(format!(
                "post {k} of thread {t} is there under its old slug and its new one"
            ));
        }
    }
    // thread -> saves printed, and the highest post they name.
    let mut printed: BTreeMap<usize, (usize, usize)> = BTreeMap::new();
    for ack in acked {
        let Ack::Child { slug, .. } = ack else {
            continue;
        };
        let (t, k) = child_post(slug).ok_or(format!("the child printed post {slug:?}"))?;
        let entry = printed.entry(t).or_default();
        entry.0 += 1;
        entry.1 = entry.1.max(k);
    }
    let mut unprinted = false;
    let threads: std::collections::BTreeSet<usize> =
        held.keys().chain(printed.keys()).copied().collect();
    for t in threads {
        let none = BTreeMap::new();
        let posts = held.get(&t).unwrap_or(&none);
        let (said, said_k) = printed.get(&t).copied().unwrap_or_default();
        let last = posts.keys().copied().max().unwrap_or(0).max(said_k) + 1;
        let mut state: BTreeMap<usize, Version> = BTreeMap::new();
        let mut applied = 0usize;
        let mut at_said = (applied >= said).then(|| state.clone());
        let mut matched = applied >= said && state == *posts;
        'saves: for k in 0..=last {
            for save in child_saves(k) {
                if matched {
                    break 'saves;
                }
                state.insert(k, save);
                applied += 1;
                if applied == said {
                    at_said = Some(state.clone());
                }
                matched = applied >= said && state == *posts;
                if matched {
                    unprinted |= applied > said;
                }
            }
        }
        if !matched {
            let expected = at_said.unwrap_or_default();
            let k = posts
                .keys()
                .chain(expected.keys())
                .copied()
                .find(|k| posts.get(k) != expected.get(k));
            return Err(match k {
                Some(k) => format!(
                    "thread {t}: post {k} holds {:?}, but the {said} saves it printed leave {:?}, and no later save of the thread leaves the store as it is",
                    posts.get(&k),
                    expected.get(&k)
                ),
                None => format!(
                    "thread {t}: the store is what its {said} printed saves leave, yet no run of its saves matched"
                ),
            });
        }
    }
    let label = match acked.last() {
        Some(Ack::Killed) => "after the child was killed",
        Some(Ack::Child { .. }) => "while the child saved",
        _ => "before the child printed a save",
    };
    count(format!(
        "{label}, {}",
        if unprinted {
            "with saves there that it never printed"
        } else {
            "every save there printed"
        }
    ));
    saves_again(store)
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}
