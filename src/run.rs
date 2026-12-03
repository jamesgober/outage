//! The test driver: runs a workload, walks its crash points, checks each
//! crash state, and reports the first one that fails.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    fmt, io,
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::Arc,
};

use crate::{
    disk::{self, Disk, Event, Mount, Op, Tree},
    explore,
    model::{Model, Names, Pending, Slot},
};

/// What the workload has been told is durable, in order.
///
/// The workload pushes one value each time the store acknowledges something;
/// the check later receives the values pushed before the crash.
#[derive(Debug)]
pub struct Acks<A> {
    values: Vec<A>,
    marker: Marker,
    error: Option<io::Error>,
}

#[derive(Debug)]
pub(crate) enum Marker {
    Disk(Arc<Disk>),
    /// Called with each acknowledgement's number.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Device(String),
}

impl<A> Acks<A> {
    pub(crate) fn new(marker: Marker) -> Self {
        Self {
            values: Vec::new(),
            marker,
            error: None,
        }
    }

    /// Records that the store acknowledged `ack` as durable just now.
    ///
    /// Every crash state from here on is checked against it. Crash points
    /// before the first acknowledgement are not checked at all, so push one
    /// as soon as the store exists.
    pub fn push(&mut self, ack: A) {
        let marked = match &self.marker {
            Marker::Disk(disk) => disk.ack(),
            Marker::Device(name) => crate::kernel::mark(name, self.values.len()),
        };
        if let Err(e) = marked {
            let _ = self.error.get_or_insert(e);
        }
        self.values.push(ack);
    }

    /// How many acknowledgements were pushed.
    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether nothing was pushed yet.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.values.is_empty()
    }

    pub(crate) fn finish(self) -> Result<Vec<A>, Error> {
        match self.error {
            Some(e) => Err(Error::Io(e)),
            None => Ok(self.values),
        }
    }
}

/// How many crash states are checked.
///
/// ```
/// use outage::Budget;
///
/// let budget = Budget::new(16, 1_000);
/// assert_eq!((budget.per_point(), budget.total()), (16, 1_000));
/// assert_eq!(Budget::exhaustive().total(), usize::MAX);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Budget {
    per_point: usize,
    total: usize,
}

impl Default for Budget {
    /// 64 states per crash point, 20,000 checks in all.
    fn default() -> Self {
        Self {
            per_point: 64,
            total: 20_000,
        }
    }
}

impl Budget {
    /// At most `per_point` states at one crash point and `total` checks in
    /// the whole run. A crash point with no more than `per_point` states has
    /// all of them checked.
    #[must_use]
    pub fn new(per_point: usize, total: usize) -> Self {
        Self {
            per_point: per_point.max(1),
            total: total.max(1),
        }
    }

    /// No limit: every state of the model at every crash point. Only for
    /// small workloads; the number of states grows with every unsynced
    /// block.
    #[must_use]
    pub fn exhaustive() -> Self {
        Self {
            per_point: usize::MAX,
            total: usize::MAX,
        }
    }

    /// The limit at one crash point.
    #[must_use]
    pub fn per_point(&self) -> usize {
        self.per_point
    }

    /// The limit over the whole run.
    #[must_use]
    pub fn total(&self) -> usize {
        self.total
    }
}

/// One crash state of a run, by number: enough to check it again alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Replay {
    /// The crash point: the crash happens just after this recorded
    /// operation (numbered from 0).
    pub point: usize,
    /// The state's number among those generated at that point.
    pub state: usize,
}

/// What a run that found no failure covered.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Report {
    /// Recorded operations, acknowledgements included.
    pub operations: usize,
    /// Acknowledgements the workload pushed.
    pub acknowledgements: usize,
    /// Crash points walked (those from the first acknowledgement on).
    pub crash_points: usize,
    /// Crash states the check ran on.
    pub states_checked: usize,
    /// Generated states skipped because the same disk had already been
    /// checked against the same acknowledgements.
    pub duplicates_skipped: usize,
    /// Whether every state the model allows at every crash point was
    /// checked. `false` when a budget cut the exploration.
    pub exhaustive: bool,
    /// The seed of the random choices.
    pub seed: u64,
}

impl fmt::Display for Report {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} crash states checked at {} crash points ({} operations, {} acknowledgements, \
             {} duplicates skipped, {}, seed {})",
            self.states_checked,
            self.crash_points,
            self.operations,
            self.acknowledgements,
            self.duplicates_skipped,
            if self.exhaustive {
                "every state of the model"
            } else {
                "a bounded sample"
            },
            self.seed
        )
    }
}

/// The files and directories of one crash state.
#[derive(Debug, Clone)]
pub struct Image {
    tree: Tree,
}

impl Image {
    /// Every path in the state with its bytes (`None` for a directory), in
    /// path order. Paths are relative to the disk and use `/`.
    #[must_use]
    pub fn entries(&self) -> Vec<(String, Option<Vec<u8>>)> {
        self.tree
            .walk()
            .into_iter()
            .map(|(path, bytes)| (path, bytes.map(<[u8]>::to_vec)))
            .collect()
    }

    /// The bytes of the file at `path` (relative, `/` separated), if the
    /// state has it.
    #[must_use]
    pub fn read(&self, path: &str) -> Option<Vec<u8>> {
        let parts: Vec<String> = path
            .split('/')
            .filter(|p| !p.is_empty())
            .map(str::to_owned)
            .collect();
        self.tree
            .lookup(&parts)
            .and_then(|ino| self.tree.file(ino))
            .map(|f| f.to_vec())
    }

    /// Writes the state into the real directory `dir`, to look at it with
    /// other tools.
    ///
    /// # Errors
    ///
    /// The real file system's error.
    pub fn write_to(&self, dir: &Path) -> io::Result<()> {
        std::fs::create_dir_all(dir)?;
        for (path, bytes) in self.tree.walk() {
            let to = path
                .split('/')
                .fold(dir.to_path_buf(), |p, part| p.join(part));
            match bytes {
                None => std::fs::create_dir_all(&to)?,
                Some(b) => std::fs::write(&to, b)?,
            }
        }
        Ok(())
    }
}

/// A crash state the check rejected.
///
/// Its `Display` is the report a test prints; the accessors give the same
/// facts as values.
#[derive(Debug, Clone)]
pub struct Failure {
    pub(crate) message: String,
    pub(crate) point: usize,
    pub(crate) operations: usize,
    pub(crate) at: String,
    pub(crate) acknowledged: usize,
    pub(crate) lost: Vec<String>,
    pub(crate) trace: Vec<String>,
    pub(crate) replay: Option<Replay>,
    pub(crate) seed: u64,
    pub(crate) rules: String,
    pub(crate) image: Option<Image>,
    pub(crate) kept_at: Option<PathBuf>,
}

impl Failure {
    /// What the check returned (or its panic message).
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The crash point: the crash happens just after this recorded
    /// operation (numbered from 0). It is the earliest crash point at which
    /// an explored state fails.
    #[must_use]
    pub fn point(&self) -> usize {
        self.point
    }

    /// How many acknowledgements had been pushed before the crash.
    #[must_use]
    pub fn acknowledged(&self) -> usize {
        self.acknowledged
    }

    /// What the crash took, one line each: writes lost or torn, lengths not
    /// updated, names not made durable. After reduction, restoring any one
    /// of them makes the check pass or changes how it fails.
    #[must_use]
    pub fn lost(&self) -> &[String] {
        &self.lost
    }

    /// How to check this state again alone ([`Outage::replay`]); `None` for
    /// the kernel backend, which keeps the failing device image instead.
    #[must_use]
    pub fn replay(&self) -> Option<Replay> {
        self.replay
    }

    /// The failing disk (in-process backend).
    #[must_use]
    pub fn image(&self) -> Option<&Image> {
        self.image.as_ref()
    }

    /// Where the failing device image was kept (kernel backend).
    #[must_use]
    pub fn kept_at(&self) -> Option<&Path> {
        self.kept_at.as_deref()
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "outage: a crash state fails the check")?;
        writeln!(f, "  the check said:  {}", self.message)?;
        writeln!(
            f,
            "  crash point:     just after operation {} of {} ({})",
            self.point, self.operations, self.at
        )?;
        writeln!(
            f,
            "  acknowledged:    {} before the crash",
            self.acknowledged
        )?;
        writeln!(f, "  rules:           {}", self.rules)?;
        if self.lost.is_empty() {
            writeln!(f, "  the crash took:  nothing that was pending")?;
        } else {
            writeln!(f, "  the crash took:")?;
            for line in &self.lost {
                writeln!(f, "    - {line}")?;
            }
        }
        if !self.trace.is_empty() {
            writeln!(f, "  recorded operations up to the crash:")?;
            for line in &self.trace {
                writeln!(f, "    {line}")?;
            }
        }
        if let Some(r) = self.replay {
            writeln!(
                f,
                "  check it again:  Outage::new().seed({}).replay(Replay {{ point: {}, state: {} }})",
                self.seed, r.point, r.state
            )?;
            writeln!(
                f,
                "                   (the state as first found, before it was reduced)"
            )?;
        }
        if let Some(p) = &self.kept_at {
            writeln!(f, "  device image:    {}", p.display())?;
        }
        Ok(())
    }
}

/// Why a run did not end in a [`Report`].
#[non_exhaustive]
pub enum Error {
    /// A crash state fails the check. This is the finding.
    Failed(Box<Failure>),
    /// The workload returned an error before any state was checked.
    Workload(String),
    /// The check fails on the final disk with no crash at all: the workload
    /// and the check disagree, and no crash state would mean anything.
    CheckFailsWithoutCrash(String),
    /// The workload pushed no acknowledgement, so there is nothing to check.
    NoAcknowledgement,
    /// [`Outage::replay`] named a crash state the recorded run does not have.
    NoSuchState(Replay),
    /// The backend is not available here (the kernel backend off Linux).
    Unsupported(&'static str),
    /// A step of the harness itself failed: a device command, a mount, a
    /// log that could not be read.
    Io(io::Error),
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Failed(failure) => failure.fmt(f),
            Error::Workload(e) => write!(f, "outage: the workload failed: {e}"),
            Error::CheckFailsWithoutCrash(e) => write!(
                f,
                "outage: the check fails on the final disk without any crash \
                 (the workload and the check disagree): {e}"
            ),
            Error::NoAcknowledgement => {
                f.write_str("outage: the workload pushed no acknowledgement; nothing to check")
            }
            Error::NoSuchState(r) => write!(
                f,
                "outage: the recorded run has no state {} at crash point {}",
                r.state, r.point
            ),
            Error::Unsupported(why) => write!(f, "outage: {why}"),
            Error::Io(e) => write!(f, "outage: {e}"),
        }
    }
}

/// The same text as `Display`, so that `unwrap()` in a test prints the
/// report and not a field dump.
impl fmt::Debug for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "\n{self}")
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Error::Io(e) => Some(e),
            _ => None,
        }
    }
}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

#[derive(Debug, Clone)]
enum Backend {
    InProcess,
    Kernel(crate::kernel::Kernel),
}

/// A crash test, configured.
///
/// [`check`](crate::check) covers the common case; this is for choosing the
/// rules, the budget, the seed or the backend.
///
/// ```
/// use std::io::Write;
/// use outage::{Budget, Model, Outage, fs};
///
/// let report = Outage::new()
///     .model(Model::strict().block(4096))
///     .budget(Budget::exhaustive())
///     .seed(7)
///     .run(
///         |dir, acks| {
///             let mut file = fs::File::create(dir.join("value"))?;
///             file.write_all(b"42")?;
///             file.sync_all()?;
///             fs::File::open(dir)?.sync_all()?;
///             acks.push("value is 42");
///             std::io::Result::Ok(())
///         },
///         |dir, _acked| match fs::read(dir.join("value")) {
///             Ok(bytes) if bytes == b"42" => Ok(()),
///             other => Err(format!("value is {other:?}")),
///         },
///     )
///     .unwrap();
/// assert!(report.exhaustive);
/// ```
#[derive(Debug, Clone)]
pub struct Outage {
    model: Model,
    budget: Budget,
    seed: u64,
    replay: Option<Replay>,
    backend: Backend,
}

impl Default for Outage {
    fn default() -> Self {
        Self::new()
    }
}

impl Outage {
    /// The in-process backend with [`Model::strict`], the default
    /// [`Budget`] and seed 0.
    #[must_use]
    pub fn new() -> Self {
        Self {
            model: Model::strict(),
            budget: Budget::default(),
            seed: 0,
            replay: None,
            backend: Backend::InProcess,
        }
    }

    /// Sets the crash rules of the in-process backend.
    #[must_use]
    pub fn model(mut self, model: Model) -> Self {
        self.model = model;
        self
    }

    /// Sets how many states are checked.
    #[must_use]
    pub fn budget(mut self, budget: Budget) -> Self {
        self.budget = budget;
        self
    }

    /// Sets the seed of the random states. The same recorded operations and
    /// the same seed give the same states in the same order.
    #[must_use]
    pub fn seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    /// Checks only the one state a [`Failure`] named, instead of exploring.
    /// Use the seed the failure printed.
    #[must_use]
    pub fn replay(mut self, replay: Replay) -> Self {
        self.replay = Some(replay);
        self
    }

    /// Runs on the Linux kernel backend instead: a real file system on a
    /// `dm-log-writes` device. See [`crate::kernel`].
    #[must_use]
    pub fn kernel(mut self, kernel: crate::kernel::Kernel) -> Self {
        self.backend = Backend::Kernel(kernel);
        self
    }

    /// Runs `workload` once, then `check` on crash states of what it did.
    ///
    /// `workload` receives the directory to build the store in and the
    /// [`Acks`] to push to. `check` receives the same directory as a crash
    /// left it and the acknowledgements pushed before the crash; it reopens
    /// the store and returns `Err` if any of them does not hold. A check
    /// that panics counts as failing.
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] with the first failing state; the other variants
    /// when the run could not be judged at all.
    pub fn run<A, W, C, EW, EC>(&self, workload: W, check: C) -> Result<Report, Error>
    where
        W: FnOnce(&Path, &mut Acks<A>) -> Result<(), EW>,
        C: Fn(&Path, &[A]) -> Result<(), EC>,
        EW: fmt::Display,
        EC: fmt::Display,
    {
        match &self.backend {
            Backend::InProcess => self.run_in_process(workload, check),
            Backend::Kernel(kernel) => crate::kernel::run(kernel, self.seed, workload, check),
        }
    }

    fn run_in_process<A, W, C, EW, EC>(&self, workload: W, check: C) -> Result<Report, Error>
    where
        W: FnOnce(&Path, &mut Acks<A>) -> Result<(), EW>,
        C: Fn(&Path, &[A]) -> Result<(), EC>,
        EW: fmt::Display,
        EC: fmt::Display,
    {
        let root = disk::fresh_root();
        let mount = Mount::new(root.clone(), Tree::empty());
        let mut acks = Acks::new(Marker::Disk(Arc::clone(&mount.0)));
        let done = workload(&root, &mut acks);
        let events = mount.0.take_events();
        let last = mount.0.snapshot();
        drop(mount);
        done.map_err(|e| Error::Workload(e.to_string()))?;
        let acks = acks.finish()?;
        if acks.is_empty() {
            return Err(Error::NoAcknowledgement);
        }
        if self.replay.is_none() {
            check_tree(&root, last, &acks, &check).map_err(Error::CheckFailsWithoutCrash)?;
        }

        let mut pending = Pending::new(Tree::empty());
        let mut passed = 0usize;
        let mut seen: HashSet<(usize, u128)> = HashSet::new();
        let mut report = Report {
            operations: events.len(),
            acknowledgements: acks.len(),
            crash_points: 0,
            states_checked: 0,
            duplicates_skipped: 0,
            exhaustive: true,
            seed: self.seed,
        };
        for (point, event) in events.iter().enumerate() {
            pending.advance(point, event, &self.model);
            if matches!(event.op, Op::Ack) {
                passed += 1;
            }
            if passed == 0 || self.replay.is_some_and(|r| r.point != point) {
                continue;
            }
            report.crash_points += 1;
            let slots = pending.slots(&self.model);
            let plan = explore::plan(
                &pending,
                &slots,
                self.budget.per_point,
                self.seed ^ (point as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15),
            );
            report.exhaustive &= plan.complete;
            let acked = acks.get(..passed).unwrap_or(&acks);
            if let Some(r) = self.replay {
                let digits = plan.states.get(r.state).ok_or(Error::NoSuchState(r))?;
                let tree = pending.image(&self.model, &slots, digits);
                report.states_checked = 1;
                report.exhaustive = false;
                return match check_tree(&root, tree.clone(), acked, &check) {
                    Ok(()) => Ok(report),
                    Err(message) => Err(Error::Failed(Box::new(self.failure(
                        &events, &pending, &slots, digits, point, passed, message, r, tree,
                    )))),
                };
            }
            for (state, digits) in plan.states.iter().enumerate() {
                let tree = pending.image(&self.model, &slots, digits);
                if !seen.insert((passed, tree.digest())) {
                    report.duplicates_skipped += 1;
                    continue;
                }
                if report.states_checked >= self.budget.total {
                    report.exhaustive = false;
                    return Ok(report);
                }
                report.states_checked += 1;
                let Err(message) = check_tree(&root, tree, acked, &check) else {
                    continue;
                };
                let fails = |digits: &[u32]| {
                    let tree = pending.image(&self.model, &slots, digits);
                    check_tree(&root, tree, acked, &check).err()
                };
                let (digits, message) = reduce(&slots, digits.clone(), message, fails);
                let tree = pending.image(&self.model, &slots, &digits);
                return Err(Error::Failed(Box::new(self.failure(
                    &events,
                    &pending,
                    &slots,
                    &digits,
                    point,
                    passed,
                    message,
                    Replay { point, state },
                    tree,
                ))));
            }
        }
        match self.replay {
            Some(r) => Err(Error::NoSuchState(r)),
            None => Ok(report),
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn failure(
        &self,
        events: &[Event],
        pending: &Pending,
        slots: &[Slot],
        digits: &[u32],
        point: usize,
        acknowledged: usize,
        message: String,
        replay: Replay,
        tree: Tree,
    ) -> Failure {
        let fates = fates(pending, slots, digits);
        let mut lost = Vec::new();
        let mut trace = Vec::new();
        let first = point.saturating_sub(39);
        if first > 0 {
            trace.push(format!("... {first} earlier operations"));
        }
        for (index, event) in events.iter().enumerate().take(point + 1) {
            let fate = fates.get(&index).map(String::as_str);
            let status = match (&event.op, fate) {
                (Op::Ack | Op::SyncFile { .. } | Op::SyncDir { .. }, _) => "",
                (_, None) => "durable",
                (_, Some("kept")) => "pending, reached the disk",
                (_, Some(f)) if f.starts_with("torn") => "pending, TORN",
                (_, Some(_)) => "pending, LOST",
            };
            if let Some(fate) = fate.filter(|f| *f != "kept") {
                lost.push(format!("operation {index}: {} ({fate})", event.what));
            }
            if index >= first {
                trace.push(format!("{index:>4}  {:<44} {status}", event.what));
            }
        }
        let names = match self.model.names() {
            Names::Strict => "a name is durable when its directory is synced",
            Names::Ordered => "names are durable in order at any sync",
        };
        Failure {
            message,
            point,
            operations: events.len(),
            at: events
                .get(point)
                .map(|e| e.what.clone())
                .unwrap_or_default(),
            acknowledged,
            lost,
            trace,
            replay: Some(replay),
            seed: self.seed,
            rules: format!("{}-byte blocks; {names}", self.model.block_size()),
            image: Some(Image { tree }),
            kept_at: None,
        }
    }
}

/// Runs the check on one crash state mounted at `root`.
fn check_tree<A, C, EC>(root: &Path, tree: Tree, acked: &[A], check: &C) -> Result<(), String>
where
    C: Fn(&Path, &[A]) -> Result<(), EC>,
    EC: fmt::Display,
{
    let mount = Mount::new(root.to_path_buf(), tree);
    let outcome = catch_unwind(AssertUnwindSafe(|| check(root, acked)));
    drop(mount);
    match outcome {
        Ok(Ok(())) => Ok(()),
        Ok(Err(e)) => Err(e.to_string()),
        Err(panic) => {
            let text = panic
                .downcast_ref::<String>()
                .map(String::as_str)
                .or_else(|| panic.downcast_ref::<&str>().copied())
                .unwrap_or("(no message)");
            Err(format!("the check panicked: {text}"))
        }
    }
}

/// Restores what the crash took, piece by piece, keeping each restoration
/// that still fails: first a whole file at a time, then single choices.
fn reduce(
    slots: &[Slot],
    mut digits: Vec<u32>,
    mut message: String,
    fails: impl Fn(&[u32]) -> Option<String>,
) -> (Vec<u32>, String) {
    let mut checks = 0usize;
    let mut attempt = |digits: &mut Vec<u32>, message: &mut String, which: &[usize]| {
        if checks >= 256 || which.iter().all(|s| digits[*s] == slots[*s].full()) {
            return;
        }
        checks += 1;
        let mut trial = digits.clone();
        for s in which {
            trial[*s] = slots[*s].full();
        }
        if let Some(m) = fails(&trial) {
            *digits = trial;
            *message = m;
        }
    };
    let mut by_file: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (s, slot) in slots.iter().enumerate() {
        if let Slot::Block { file, .. } | Slot::Len { file, .. } = slot {
            by_file.entry(*file).or_default().push(s);
        }
    }
    for group in by_file.values() {
        attempt(&mut digits, &mut message, group);
    }
    for s in 0..slots.len() {
        attempt(&mut digits, &mut message, &[s]);
    }
    (digits, message)
}

/// What became of each pending operation, by event index: `kept`, or a
/// description of the loss.
fn fates(pending: &Pending, slots: &[Slot], digits: &[u32]) -> BTreeMap<usize, String> {
    let mut out = BTreeMap::new();
    for (slot, digit) in slots.iter().zip(digits) {
        if let Slot::Names { ops } = slot {
            for (pos, i) in ops.iter().enumerate() {
                if let Some((event, _)) = pending.names.get(*i as usize) {
                    let fate = if (pos as u32) < *digit {
                        "kept"
                    } else {
                        "the name change did not reach the disk"
                    };
                    let _ = out.insert(*event, fate.to_owned());
                }
            }
        }
    }
    for (file, ops) in &pending.files {
        // Per pending operation: blocks it touches, and how many kept it.
        let mut touched: BTreeMap<u32, (usize, usize)> = BTreeMap::new();
        let mut len_digit = None;
        let mut len_after: &[u32] = &[];
        let mut lens: &[u64] = &[];
        for (slot, digit) in slots.iter().zip(digits) {
            match slot {
                Slot::Block {
                    file: f, ops: list, ..
                } if f == file => {
                    for (pos, j) in list.iter().enumerate() {
                        let entry = touched.entry(*j).or_default();
                        entry.0 += 1;
                        if (pos as u32) < *digit {
                            entry.1 += 1;
                        }
                    }
                }
                Slot::Len {
                    file: f,
                    lens: l,
                    after,
                } if f == file => {
                    len_digit = Some(*digit);
                    len_after = after;
                    lens = l;
                }
                _ => {}
            }
        }
        // The operations whose length the file kept: those up to the last
        // one that gives the chosen length.
        let covered: BTreeSet<usize> = match len_digit {
            None => (0..ops.len()).collect(),
            Some(d) => {
                let upto = len_after.iter().rposition(|a| *a == d).map_or(0, |p| p + 1);
                (0..upto).collect()
            }
        };
        let chosen_len = len_digit.and_then(|d| lens.get(d as usize).copied());
        for (j, (event, _)) in ops.iter().enumerate() {
            let (all, kept) = touched.get(&(j as u32)).copied().unwrap_or((0, 0));
            let fate = if kept < all && kept == 0 {
                "its bytes did not reach the disk".to_owned()
            } else if kept < all {
                format!("torn: {kept} of its {all} blocks reached the disk")
            } else if !covered.contains(&j) {
                match chosen_len {
                    Some(len) => format!("the file's length stayed {len}"),
                    None => "the file's length did not change".to_owned(),
                }
            } else {
                "kept".to_owned()
            };
            let _ = out.insert(*event, fate);
        }
    }
    out
}

/// Checks that everything a store acknowledged survives a power cut, with
/// the default rules and budget.
///
/// `workload` builds the store under the directory it is given and pushes an
/// acknowledgement each time the store says something is durable. `check`
/// is run on every explored crash state with the acknowledgements pushed
/// before the crash, and returns `Err` if one of them does not hold.
///
/// ```
/// use std::io::Write;
/// use outage::fs;
///
/// let report = outage::check(
///     |dir, acks| {
///         let path = dir.join("counter");
///         for n in 0u8..3 {
///             // Write a new file, sync it, rename it into place, sync the
///             // directory: the value is durable only then.
///             let tmp = dir.join("counter.tmp");
///             let mut file = fs::File::create(&tmp)?;
///             file.write_all(&[n])?;
///             file.sync_all()?;
///             fs::rename(&tmp, &path)?;
///             fs::File::open(dir)?.sync_all()?;
///             acks.push(n);
///         }
///         std::io::Result::Ok(())
///     },
///     |dir, acked: &[u8]| {
///         let last = acked.last().copied();
///         match fs::read(dir.join("counter")) {
///             // The last acknowledged value, or the one being written.
///             Ok(b) if b.len() == 1 && Some(b[0]) >= last => Ok(()),
///             other => Err(format!("counter is {other:?}, acknowledged {last:?}")),
///         }
///     },
/// )
/// .unwrap();
/// assert!(report.states_checked > 0);
/// ```
///
/// # Errors
///
/// As [`Outage::run`].
pub fn check<A, W, C, EW, EC>(workload: W, check: C) -> Result<Report, Error>
where
    W: FnOnce(&Path, &mut Acks<A>) -> Result<(), EW>,
    C: Fn(&Path, &[A]) -> Result<(), EC>,
    EW: fmt::Display,
    EC: fmt::Display,
{
    Outage::new().run(workload, check)
}
