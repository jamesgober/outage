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
    disk::{self, Disk, Event, FileOp, Mount, Op, Tree},
    explore,
    model::{Model, Names, Pending, Slot},
    rng::Rng,
};

/// What the workload has been told is durable, in order.
///
/// The workload pushes one value each time the store acknowledges something;
/// the check later receives the values pushed before the crash.
///
/// A change that a crash may leave either done or not done needs two
/// values: one pushed before it starts, saying what it would make, and one
/// after the store acknowledges it. A check that finds the first without
/// the second accepts both outcomes.
///
/// ```
/// #[derive(Debug, PartialEq)]
/// enum Ack {
///     Replacing { to: u64 },
///     Replaced { to: u64 },
/// }
///
/// # fn put(_: u64) -> std::io::Result<()> { Ok(()) }
/// # fn workload(acks: &mut outage::Acks<Ack>) -> std::io::Result<()> {
/// acks.push(Ack::Replacing { to: 7 });
/// put(7)?;
/// acks.push(Ack::Replaced { to: 7 });
/// # Ok(())
/// # }
/// ```
#[derive(Debug)]
pub struct Acks<A> {
    values: Vec<A>,
    marker: Marker,
    error: Option<io::Error>,
}

#[derive(Debug)]
pub(crate) enum Marker {
    Disk(Arc<Disk>),
    /// The kernel backend's device: each acknowledgement is a mark in its
    /// log, and a push can be the moment the device starts failing.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    Device(crate::kernel::Marks),
    /// A dry run: nothing is recorded, so there is nothing to mark.
    None,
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
    ///
    /// # Examples
    ///
    /// ```
    /// use std::io::Write;
    /// use outage::fs;
    ///
    /// let report = outage::check(
    ///     |dir, acks| {
    ///         let mut log = fs::File::create(dir.join("log"))?;
    ///         fs::File::open(dir)?.sync_all()?;
    ///         // The log exists, with no record yet.
    ///         acks.push(0);
    ///         log.write_all(&[1])?;
    ///         log.sync_data()?;
    ///         // The log has one record.
    ///         acks.push(1);
    ///         std::io::Result::Ok(())
    ///     },
    ///     // The last value pushed is how many records the log must hold.
    ///     |dir, acked: &[usize]| match fs::read(dir.join("log")) {
    ///         Ok(log) if Some(&log.len()) >= acked.last() => Ok(()),
    ///         other => Err(format!("the log is {other:?}, acknowledged {acked:?}")),
    ///     },
    /// )
    /// .unwrap();
    /// assert_eq!(report.acknowledgements, 2);
    /// ```
    pub fn push(&mut self, ack: A) {
        let marked = match &mut self.marker {
            Marker::Disk(disk) => disk.ack(),
            Marker::Device(marks) => marks.pushed(self.values.len()),
            Marker::None => Ok(()),
        };
        if let Err(e) = marked {
            let _ = self.error.get_or_insert(e);
        }
        self.values.push(ack);
    }

    /// How many acknowledgements were pushed.
    ///
    /// # Examples
    ///
    /// ```
    /// let report = outage::check(
    ///     |_dir, acks| {
    ///         acks.push("first");
    ///         acks.push("second");
    ///         assert_eq!(acks.len(), 2);
    ///         std::io::Result::Ok(())
    ///     },
    ///     |_dir, _acked: &[&str]| Ok::<(), String>(()),
    /// )
    /// .unwrap();
    /// assert_eq!(report.acknowledgements, 2);
    /// ```
    #[must_use]
    pub fn len(&self) -> usize {
        self.values.len()
    }

    /// Whether nothing was pushed yet.
    ///
    /// # Examples
    ///
    /// ```
    /// let report = outage::check(
    ///     |_dir, acks| {
    ///         assert!(acks.is_empty());
    ///         acks.push("created");
    ///         assert!(!acks.is_empty());
    ///         std::io::Result::Ok(())
    ///     },
    ///     |_dir, _acked: &[&str]| Ok::<(), String>(()),
    /// )
    /// .unwrap();
    /// assert_eq!(report.acknowledgements, 1);
    /// ```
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
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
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
    /// all of them checked. One with more is sampled: `per_point` states,
    /// and never more than 65,536, since a sample is held in memory.
    ///
    /// The small number comes first. Both are of one type, so the two the
    /// wrong way round compile as well: `Budget::new(20_000, 64)` is a run
    /// that stops after 64 checks. The report shows it: `states_checked`
    /// stops at 64 and `exhaustive` is `false`.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Budget;
    ///
    /// let budget = Budget::new(128, 50_000);
    /// assert_eq!(budget.per_point(), 128);
    /// // Zero is taken as one: a run always checks something.
    /// assert_eq!(Budget::new(0, 0), Budget::new(1, 1));
    /// ```
    #[must_use]
    pub fn new(per_point: usize, total: usize) -> Self {
        Self {
            per_point: per_point.max(1),
            total: total.max(1),
        }
    }

    /// No limit: every state of the model at every crash point. Only for
    /// small workloads; the number of states grows with every unsynced
    /// block. The states are counted through, not listed, so a long run
    /// costs time and not memory. A crash point with more states than a
    /// `usize` counts is sampled instead, and the report says the run was
    /// not exhaustive.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::io::Write;
    /// use outage::{Budget, Outage, fs};
    ///
    /// let report = Outage::new()
    ///     .budget(Budget::exhaustive())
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
    /// // Nothing was left out, so the report can say so.
    /// assert!(report.exhaustive);
    /// ```
    #[must_use]
    pub fn exhaustive() -> Self {
        Self {
            per_point: usize::MAX,
            total: usize::MAX,
        }
    }

    /// The limit at one crash point.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Budget;
    ///
    /// assert_eq!(Budget::new(16, 1_000).per_point(), 16);
    /// assert_eq!(Budget::default().per_point(), 64);
    /// ```
    #[must_use]
    pub fn per_point(&self) -> usize {
        self.per_point
    }

    /// The limit over the whole run.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Budget;
    ///
    /// assert_eq!(Budget::new(16, 1_000).total(), 1_000);
    /// assert_eq!(Budget::default().total(), 20_000);
    /// ```
    #[must_use]
    pub fn total(&self) -> usize {
        self.total
    }
}

/// One crash state of a run, by number: enough to check it again alone.
///
/// A [`Failure`] gives one ([`Failure::replay`]) and prints it as the code
/// that builds it; [`Outage::replay`] takes it.
///
/// ```
/// use outage::Replay;
///
/// let first = Replay::new(12, 3);
/// assert_eq!((first.point(), first.state(), first.recovery_crash()), (12, 3, None));
/// // A state that needs a second crash, inside recovery.
/// let second = first.during_recovery(2, 1);
/// assert_eq!(second.recovery_crash(), Some((2, 1)));
/// assert_eq!(second.to_string(), "Replay::new(12, 3).during_recovery(2, 1)");
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Replay {
    point: usize,
    state: usize,
    recovery: Option<(usize, usize)>,
}

impl Replay {
    /// State number `state` at crash point `point` of the workload.
    ///
    /// # Examples
    ///
    /// A failure's report prints this call. Pasted into the test, it names
    /// the same state again:
    ///
    /// ```
    /// use outage::{Outage, Replay};
    ///
    /// let replay = Replay::new(7, 0);
    /// assert_eq!((replay.point(), replay.state()), (7, 0));
    /// let again = Outage::new().seed(0).replay(replay);
    /// # let _ = again;
    /// ```
    #[must_use]
    pub fn new(point: usize, state: usize) -> Self {
        Self {
            point,
            state,
            recovery: None,
        }
    }

    /// The state a second crash leaves: recovery ran on this state, and was
    /// cut just after its own operation `point`, in state number `state`
    /// there.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Replay;
    ///
    /// // The first crash is state 0 at point 7. Recovery ran on it and was
    /// // cut after its operation 1, in state 4 there.
    /// let replay = Replay::new(7, 0).during_recovery(1, 4);
    /// assert_eq!(replay.recovery_crash(), Some((1, 4)));
    /// assert_eq!((replay.point(), replay.state()), (7, 0));
    /// ```
    #[must_use]
    pub fn during_recovery(mut self, point: usize, state: usize) -> Self {
        self.recovery = Some((point, state));
        self
    }

    /// The crash point: the crash happens just after this recorded
    /// operation (numbered from 0).
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Replay;
    ///
    /// assert_eq!(Replay::new(12, 3).point(), 12);
    /// // A second crash does not move the first.
    /// assert_eq!(Replay::new(12, 3).during_recovery(2, 1).point(), 12);
    /// ```
    #[must_use]
    pub fn point(&self) -> usize {
        self.point
    }

    /// The state's number among those generated at that point.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Replay;
    ///
    /// assert_eq!(Replay::new(12, 3).state(), 3);
    /// ```
    #[must_use]
    pub fn state(&self) -> usize {
        self.state
    }

    /// For a state that needs a second crash, during recovery: the crash
    /// point among the operations recovery did on the first state, and the
    /// state's number there.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Replay;
    ///
    /// let first = Replay::new(12, 3);
    /// assert_eq!(first.recovery_crash(), None);
    /// assert_eq!(first.during_recovery(2, 1).recovery_crash(), Some((2, 1)));
    /// ```
    #[must_use]
    pub fn recovery_crash(&self) -> Option<(usize, usize)> {
        self.recovery
    }
}

/// The code that builds this value, as a failure's report prints it.
impl fmt::Display for Replay {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Replay::new({}, {})", self.point, self.state)?;
        if let Some((point, state)) = self.recovery {
            write!(f, ".during_recovery({point}, {state})")?;
        }
        Ok(())
    }
}

/// What a run that found no failure covered.
///
/// # Examples
///
/// ```
/// use std::io::Write;
/// use outage::fs;
///
/// let report = outage::check(
///     |dir, acks| {
///         let mut file = fs::File::create(dir.join("value"))?;
///         file.write_all(b"42")?;
///         file.sync_all()?;
///         fs::File::open(dir)?.sync_all()?;
///         acks.push("value is 42");
///         std::io::Result::Ok(())
///     },
///     |dir, _acked: &[&str]| match fs::read(dir.join("value")) {
///         Ok(bytes) if bytes == b"42" => Ok(()),
///         other => Err(format!("value is {other:?}")),
///     },
/// )
/// .unwrap();
/// // Four file operations and the acknowledgement.
/// assert_eq!((report.operations, report.acknowledgements), (5, 1));
/// assert!(report.states_checked > 0 && report.exhaustive);
/// // `Display` puts the counts on one line.
/// assert!(report.to_string().contains("crash states checked"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Report {
    /// Recorded operations, acknowledgements included.
    pub operations: usize,
    /// Acknowledgements the workload pushed.
    pub acknowledgements: usize,
    /// Crash points walked (those from the first acknowledgement on).
    pub crash_points: usize,
    /// Crash points no state was checked at, because the budget's total
    /// left none for them. Zero unless the total is smaller than the number
    /// of crash points.
    pub crash_points_skipped: usize,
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
    /// Crash points inside recovery: operations of the check itself after
    /// which a second crash was tried, over all the crash states it ran on.
    pub recovery_crash_points: usize,
    /// States of a second crash, during recovery, that the check ran on.
    pub recovery_states_checked: usize,
    /// Whether, for every crash state of the workload, every state of a
    /// second crash during recovery was checked too. `false` when a budget
    /// cut either exploration, and when crashes during recovery are off.
    pub recovery_exhaustive: bool,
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
        )?;
        if self.crash_points_skipped > 0 {
            write!(
                f,
                "; {} crash points not reached",
                self.crash_points_skipped
            )?;
        }
        if self.recovery_states_checked > 0 {
            write!(
                f,
                "; {} more after a second crash at {} points inside recovery ({})",
                self.recovery_states_checked,
                self.recovery_crash_points,
                if self.recovery_exhaustive {
                    "every state of the model"
                } else {
                    "a bounded sample"
                }
            )?;
        }
        Ok(())
    }
}

/// The files and directories of one crash state.
///
/// # Examples
///
/// The failing run is the one shown on [`Failure`]: a store that
/// acknowledges a byte it never synced.
///
/// ```
/// # use std::{io::Write, path::Path};
/// # use outage::{Acks, fs};
/// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
/// #     let mut file = fs::File::create(dir.join("byte"))?;
/// #     fs::File::open(dir)?.sync_all()?;
/// #     file.write_all(&[7])?;
/// #     acks.push(7);
/// #     Ok(())
/// # }
/// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
/// #     match fs::read(dir.join("byte")) {
/// #         Ok(bytes) if bytes == acked => Ok(()),
/// #         _ => Err("the byte is gone"),
/// #     }
/// # }
/// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
///     panic!("the lost byte was not caught");
/// };
/// let image = failure.image().unwrap();
/// // The file kept its new length and lost the byte, so it reads as zero.
/// assert_eq!(image.read("byte"), Some(vec![0]));
/// ```
#[derive(Debug, Clone)]
pub struct Image {
    tree: Tree,
}

impl Image {
    /// Every path in the state with its bytes (`None` for a directory), in
    /// path order. Paths are relative to the disk and use `/`.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// let entries = failure.image().unwrap().entries();
    /// // One file, one byte long, and the byte reads as zero.
    /// assert_eq!(entries, [("byte".to_string(), Some(vec![0]))]);
    /// ```
    #[must_use]
    pub fn entries(&self) -> Vec<(String, Option<Vec<u8>>)> {
        self.tree
            .walk()
            .into_iter()
            .map(|(path, bytes)| (path, bytes.map(crate::bytes::Bytes::to_vec)))
            .collect()
    }

    /// The bytes of the file at `path` (relative, `/` separated), if the
    /// state has it.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// let image = failure.image().unwrap();
    /// assert_eq!(image.read("byte"), Some(vec![0]));
    /// assert_eq!(image.read("no/such/file"), None);
    /// ```
    #[must_use]
    pub fn read(&self, path: impl AsRef<Path>) -> Option<Vec<u8>> {
        // `/` separates on every platform, as in the report.
        let parts: Vec<String> = path
            .as_ref()
            .to_string_lossy()
            .split(['/', std::path::MAIN_SEPARATOR])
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
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// let dir = std::env::temp_dir().join(format!("outage-doc-image-{}", std::process::id()));
    /// failure.image().unwrap().write_to(&dir).unwrap();
    /// // A real file now, for `hexdump` or the store's own tools.
    /// assert_eq!(std::fs::read(dir.join("byte")).unwrap(), [0]);
    /// # let _ = std::fs::remove_dir_all(&dir);
    /// ```
    ///
    /// # Errors
    ///
    /// The real file system's error.
    pub fn write_to(&self, dir: impl AsRef<Path>) -> io::Result<()> {
        let dir = dir.as_ref();
        std::fs::create_dir_all(dir)?;
        for (path, bytes) in self.tree.walk() {
            let to = path
                .split('/')
                .fold(dir.to_path_buf(), |p, part| p.join(part));
            match bytes {
                None => std::fs::create_dir_all(&to)?,
                Some(b) => {
                    let mut file = std::fs::File::create(&to)?;
                    for piece in b.pieces() {
                        io::Write::write_all(&mut file, piece)?;
                    }
                }
            }
        }
        Ok(())
    }
}

/// A crash state the check rejected.
///
/// Its `Display` is the report a test prints; the accessors give the same
/// facts as values.
///
/// # Examples
///
/// ```
/// use std::{io::Write, path::Path};
/// use outage::{Acks, fs};
///
/// // A store that acknowledges a byte it never synced.
/// fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
///     let mut file = fs::File::create(dir.join("byte"))?;
///     fs::File::open(dir)?.sync_all()?;
///     file.write_all(&[7])?;
///     acks.push(7);
///     Ok(())
/// }
///
/// fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
///     match fs::read(dir.join("byte")) {
///         Ok(bytes) if bytes == acked => Ok(()),
///         _ => Err("the byte is gone"),
///     }
/// }
///
/// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
///     panic!("the lost byte was not caught");
/// };
/// assert_eq!(failure.message(), "the byte is gone");
/// assert!(failure.lost()[0].contains("write byte"));
/// // `Display` is the whole report, with the check's message in it.
/// assert!(failure.to_string().contains("the byte is gone"));
/// ```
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
    pub(crate) recovery: Option<RecoveryCrash>,
}

/// The second crash of a [`Failure`] that needs two: the one that cut
/// recovery.
///
/// The first crash left a state the check accepted. The operations the check
/// did on it (the store's recovery) were recorded, and a crash part-way
/// through them left the state that fails.
///
/// # Examples
///
/// ```
/// use std::{io::Write, path::Path};
/// use outage::{Acks, fs};
///
/// // The workload leaves one byte in a journal, and all of it is durable.
/// fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
///     fs::File::create(dir.join("data"))?.sync_all()?;
///     let mut journal = fs::File::create(dir.join("journal"))?;
///     journal.write_all(&[7])?;
///     journal.sync_all()?;
///     fs::File::open(dir)?.sync_all()?;
///     acks.push(7);
///     Ok(())
/// }
///
/// // Recovery moves the journal into the data file.
/// fn recover(dir: &Path) -> std::io::Result<Vec<u8>> {
///     let journal = fs::read(dir.join("journal"))?;
///     if !journal.is_empty() {
///         let mut data = fs::File::create(dir.join("data"))?;
///         data.write_all(&journal)?;
///         // The bug: the journal is emptied before the data is synced.
///         fs::File::create(dir.join("journal"))?.sync_all()?;
///         data.sync_all()?;
///     }
///     fs::read(dir.join("data"))
/// }
///
/// fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
///     match recover(dir) {
///         Ok(found) if found == acked => Ok(()),
///         _ => Err("the byte is gone"),
///     }
/// }
///
/// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
///     panic!("the cut recovery was not caught");
/// };
/// let second = failure.recovery_crash().expect("a crash during recovery");
/// // The first crash took nothing. The second took the data recovery wrote
/// // and kept the emptied journal.
/// assert!(failure.lost().is_empty());
/// assert!(second.lost()[0].contains("write data"));
/// assert_eq!(failure.image().unwrap().read("journal"), Some(vec![]));
/// ```
#[derive(Debug, Clone)]
pub struct RecoveryCrash {
    point: usize,
    operations: usize,
    at: String,
    lost: Vec<String>,
    trace: Vec<String>,
}

impl RecoveryCrash {
    pub(crate) fn new(
        point: usize,
        operations: usize,
        at: String,
        lost: Vec<String>,
        trace: Vec<String>,
    ) -> Self {
        Self {
            point,
            operations,
            at,
            lost,
            trace,
        }
    }

    /// The second crash point: just after this operation of recovery
    /// (numbered from 0). On the kernel backend, just after this entry of
    /// the log of what recovery wrote.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`RecoveryCrash`]: a store whose
    /// recovery empties its journal before it syncs the data.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     fs::File::create(dir.join("data"))?.sync_all()?;
    /// #     let mut journal = fs::File::create(dir.join("journal"))?;
    /// #     journal.write_all(&[7])?;
    /// #     journal.sync_all()?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn recover(dir: &Path) -> std::io::Result<Vec<u8>> {
    /// #     let journal = fs::read(dir.join("journal"))?;
    /// #     if !journal.is_empty() {
    /// #         let mut data = fs::File::create(dir.join("data"))?;
    /// #         data.write_all(&journal)?;
    /// #         fs::File::create(dir.join("journal"))?.sync_all()?;
    /// #         data.sync_all()?;
    /// #     }
    /// #     fs::read(dir.join("data"))
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match recover(dir) {
    /// #         Ok(found) if found == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the cut recovery was not caught");
    /// };
    /// let second = failure.recovery_crash().expect("a crash during recovery");
    /// // Recovery's operation 0 wrote the data and operation 1 cut the journal.
    /// // The second crash comes just after the cut.
    /// assert_eq!(second.point(), 1);
    /// ```
    #[must_use]
    pub fn point(&self) -> usize {
        self.point
    }

    /// How many operations recovery did on the first crash state when
    /// nothing cut it (kernel backend: how many entries were logged).
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`RecoveryCrash`]: a store whose
    /// recovery empties its journal before it syncs the data.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     fs::File::create(dir.join("data"))?.sync_all()?;
    /// #     let mut journal = fs::File::create(dir.join("journal"))?;
    /// #     journal.write_all(&[7])?;
    /// #     journal.sync_all()?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn recover(dir: &Path) -> std::io::Result<Vec<u8>> {
    /// #     let journal = fs::read(dir.join("journal"))?;
    /// #     if !journal.is_empty() {
    /// #         let mut data = fs::File::create(dir.join("data"))?;
    /// #         data.write_all(&journal)?;
    /// #         fs::File::create(dir.join("journal"))?.sync_all()?;
    /// #         data.sync_all()?;
    /// #     }
    /// #     fs::read(dir.join("data"))
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match recover(dir) {
    /// #         Ok(found) if found == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the cut recovery was not caught");
    /// };
    /// let second = failure.recovery_crash().expect("a crash during recovery");
    /// // The write of the data, the cut of the journal, and a sync of each.
    /// assert_eq!(second.operations(), 4);
    /// assert!(second.point() < second.operations());
    /// ```
    #[must_use]
    pub fn operations(&self) -> usize {
        self.operations
    }

    /// The operation of recovery the second crash came just after, as the
    /// report prints it.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`RecoveryCrash`]: a store whose
    /// recovery empties its journal before it syncs the data.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     fs::File::create(dir.join("data"))?.sync_all()?;
    /// #     let mut journal = fs::File::create(dir.join("journal"))?;
    /// #     journal.write_all(&[7])?;
    /// #     journal.sync_all()?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn recover(dir: &Path) -> std::io::Result<Vec<u8>> {
    /// #     let journal = fs::read(dir.join("journal"))?;
    /// #     if !journal.is_empty() {
    /// #         let mut data = fs::File::create(dir.join("data"))?;
    /// #         data.write_all(&journal)?;
    /// #         fs::File::create(dir.join("journal"))?.sync_all()?;
    /// #         data.sync_all()?;
    /// #     }
    /// #     fs::read(dir.join("data"))
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match recover(dir) {
    /// #         Ok(found) if found == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the cut recovery was not caught");
    /// };
    /// let second = failure.recovery_crash().expect("a crash during recovery");
    /// // Recovery had just cut the journal.
    /// assert!(second.operation().contains("journal"));
    /// ```
    #[must_use]
    pub fn operation(&self) -> &str {
        &self.at
    }

    /// Recovery's operations up to the second crash, one line each, with
    /// what became of each.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`RecoveryCrash`]: a store whose
    /// recovery empties its journal before it syncs the data.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     fs::File::create(dir.join("data"))?.sync_all()?;
    /// #     let mut journal = fs::File::create(dir.join("journal"))?;
    /// #     journal.write_all(&[7])?;
    /// #     journal.sync_all()?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn recover(dir: &Path) -> std::io::Result<Vec<u8>> {
    /// #     let journal = fs::read(dir.join("journal"))?;
    /// #     if !journal.is_empty() {
    /// #         let mut data = fs::File::create(dir.join("data"))?;
    /// #         data.write_all(&journal)?;
    /// #         fs::File::create(dir.join("journal"))?.sync_all()?;
    /// #         data.sync_all()?;
    /// #     }
    /// #     fs::read(dir.join("data"))
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match recover(dir) {
    /// #         Ok(found) if found == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the cut recovery was not caught");
    /// };
    /// let second = failure.recovery_crash().expect("a crash during recovery");
    /// assert_eq!(second.trace().len(), 2);
    /// assert!(second.trace()[0].contains("write data"));
    /// ```
    #[must_use]
    pub fn trace(&self) -> &[String] {
        &self.trace
    }

    /// What the second crash took of recovery's own pending operations, one
    /// line each.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`RecoveryCrash`]: a store whose
    /// recovery empties its journal before it syncs the data.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     fs::File::create(dir.join("data"))?.sync_all()?;
    /// #     let mut journal = fs::File::create(dir.join("journal"))?;
    /// #     journal.write_all(&[7])?;
    /// #     journal.sync_all()?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn recover(dir: &Path) -> std::io::Result<Vec<u8>> {
    /// #     let journal = fs::read(dir.join("journal"))?;
    /// #     if !journal.is_empty() {
    /// #         let mut data = fs::File::create(dir.join("data"))?;
    /// #         data.write_all(&journal)?;
    /// #         fs::File::create(dir.join("journal"))?.sync_all()?;
    /// #         data.sync_all()?;
    /// #     }
    /// #     fs::read(dir.join("data"))
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match recover(dir) {
    /// #         Ok(found) if found == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the cut recovery was not caught");
    /// };
    /// let second = failure.recovery_crash().expect("a crash during recovery");
    /// // The data recovery wrote is gone. The cut of the journal is not listed:
    /// // it reached the disk.
    /// assert_eq!(second.lost().len(), 1);
    /// assert!(second.lost()[0].contains("write data"));
    /// ```
    #[must_use]
    pub fn lost(&self) -> &[String] {
        &self.lost
    }
}

impl Failure {
    /// What the check returned (or its panic message).
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// assert_eq!(failure.message(), "the byte is gone");
    /// ```
    #[must_use]
    pub fn message(&self) -> &str {
        &self.message
    }

    /// The crash point: the crash happens just after this recorded
    /// operation (numbered from 0). It is the earliest crash point at which
    /// an explored state fails.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// // Operations 0 to 2 are the create, the directory sync and the write.
    /// // Operation 3 is the acknowledgement, and the crash comes just after it.
    /// assert_eq!(failure.point(), 3);
    /// ```
    #[must_use]
    pub fn point(&self) -> usize {
        self.point
    }

    /// How many acknowledgements had been pushed before the crash.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// assert_eq!(failure.acknowledged(), 1);
    /// ```
    #[must_use]
    pub fn acknowledged(&self) -> usize {
        self.acknowledged
    }

    /// How many operations the workload recorded in all, acknowledgements
    /// included (kernel backend: how many entries its log has). The crash
    /// point is one of them: [`Self::point`].
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// // A create, a directory sync, the write, and the acknowledgement.
    /// assert_eq!(failure.operations(), 4);
    /// assert!(failure.point() < failure.operations());
    /// ```
    #[must_use]
    pub fn operations(&self) -> usize {
        self.operations
    }

    /// The operation the crash came just after, as the report prints it.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// // The crash that shows it is the one just after the acknowledgement.
    /// assert_eq!(failure.operation(), "ack #0");
    /// ```
    #[must_use]
    pub fn operation(&self) -> &str {
        &self.at
    }

    /// The recorded operations up to the crash, one line each, with what
    /// became of each: the lines under "recorded operations up to the crash"
    /// in the report. A long record is shortened to its last forty.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// assert_eq!(failure.trace().len(), 4);
    /// assert!(failure.trace()[2].contains("write byte"));
    /// assert!(failure.trace()[2].contains("LOST"));
    /// ```
    #[must_use]
    pub fn trace(&self) -> &[String] {
        &self.trace
    }

    /// The seed of the run that found this.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// assert_eq!(failure.seed(), 0);
    /// ```
    #[must_use]
    pub fn seed(&self) -> u64 {
        self.seed
    }

    /// The rules the run was under, as the report prints them: the block
    /// size and the name rule in process, the file system and what the
    /// device was set to do on the kernel backend.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// assert!(failure.rules().starts_with("512-byte blocks"));
    /// ```
    #[must_use]
    pub fn rules(&self) -> &str {
        &self.rules
    }

    /// What the crash took, one line each: writes lost or torn, lengths not
    /// updated, names not made durable. After reduction, restoring any one
    /// of them makes the check pass or changes how it fails.
    /// For a failure with a second crash this is what the first one took.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// // One loss is enough to fail the check: the write that was never synced.
    /// assert_eq!(failure.lost().len(), 1);
    /// assert!(failure.lost()[0].contains("write byte"));
    /// ```
    #[must_use]
    pub fn lost(&self) -> &[String] {
        &self.lost
    }

    /// The second crash, when the failure needs one: the state the first
    /// crash left passes the check, and a crash during the recovery the
    /// check did on it leaves the state that fails.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`RecoveryCrash`]: a store whose
    /// recovery empties its journal before it syncs the data.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     fs::File::create(dir.join("data"))?.sync_all()?;
    /// #     let mut journal = fs::File::create(dir.join("journal"))?;
    /// #     journal.write_all(&[7])?;
    /// #     journal.sync_all()?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn recover(dir: &Path) -> std::io::Result<Vec<u8>> {
    /// #     let journal = fs::read(dir.join("journal"))?;
    /// #     if !journal.is_empty() {
    /// #         let mut data = fs::File::create(dir.join("data"))?;
    /// #         data.write_all(&journal)?;
    /// #         fs::File::create(dir.join("journal"))?.sync_all()?;
    /// #         data.sync_all()?;
    /// #     }
    /// #     fs::read(dir.join("data"))
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match recover(dir) {
    /// #         Ok(found) if found == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the cut recovery was not caught");
    /// };
    /// let second = failure.recovery_crash().expect("a crash during recovery");
    /// // The first crash took nothing. The second took the data recovery wrote.
    /// assert!(failure.lost().is_empty());
    /// assert!(second.lost()[0].contains("write data"));
    /// ```
    #[must_use]
    pub fn recovery_crash(&self) -> Option<&RecoveryCrash> {
        self.recovery.as_ref()
    }

    /// How to check this state again alone ([`Outage::replay`]); `None` for
    /// the kernel backend, which keeps the failing device image instead.
    ///
    /// It names the state as the run first found it. [`Failure::lost`] and
    /// [`Failure::image`] are that state after it was reduced, with
    /// everything given back that the failure does not need, so the replay
    /// may show more losses than the failure lists.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// let replay = failure.replay().expect("an in-process run names the state");
    /// assert_eq!(replay.point(), failure.point());
    /// // The report prints it as code to paste.
    /// assert!(failure.to_string().contains(&replay.to_string()));
    /// ```
    #[must_use]
    pub fn replay(&self) -> Option<Replay> {
        self.replay
    }

    /// The failing disk (in-process backend). After a second crash, the
    /// disk that one left.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// let image = failure.image().expect("an in-process run keeps the disk");
    /// // The file kept its new length and lost the byte, so it reads as zero.
    /// assert_eq!(image.read("byte"), Some(vec![0]));
    /// ```
    #[must_use]
    pub fn image(&self) -> Option<&Image> {
        self.image.as_ref()
    }

    /// Where the failing device image was kept (kernel backend). After a
    /// second crash, the image that one left.
    ///
    /// The file is the device as the crash left it: no file system has
    /// mounted it. Mounting it replays the journal into it, and a store's
    /// recovery writes to it, so mount a copy to keep the state.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// let Err(outage::Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// // That run was in process: no device image, and the disk is in `image`.
    /// assert!(failure.kept_at().is_none());
    /// assert!(failure.image().is_some());
    /// ```
    #[must_use]
    pub fn kept_at(&self) -> Option<&Path> {
        self.kept_at.as_deref()
    }
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let twice = self.recovery.is_some();
        if twice {
            writeln!(
                f,
                "outage: a crash during recovery leaves a state that fails the check"
            )?;
        } else {
            writeln!(f, "outage: a crash state fails the check")?;
        }
        writeln!(f, "  the check said:  {}", self.message)?;
        writeln!(
            f,
            "  {}just after operation {} of {} ({})",
            if twice {
                "first crash:     "
            } else {
                "crash point:     "
            },
            self.point,
            self.operations,
            self.at
        )?;
        writeln!(
            f,
            "  acknowledged:    {} before the crash",
            self.acknowledged
        )?;
        writeln!(f, "  rules:           {}", self.rules)?;
        let took = if twice {
            "the first crash took:"
        } else {
            "the crash took:"
        };
        if self.lost.is_empty() {
            writeln!(f, "  {took:<16} nothing that was pending")?;
        } else {
            writeln!(f, "  {took}")?;
            for line in &self.lost {
                writeln!(f, "    - {line}")?;
            }
        }
        if let Some(second) = &self.recovery {
            writeln!(
                f,
                "  recovery ran on that state and the check passed; then a second crash cut recovery"
            )?;
            writeln!(
                f,
                "  second crash:    just after recovery operation {} of {} ({})",
                second.point, second.operations, second.at
            )?;
            if second.lost.is_empty() {
                writeln!(f, "  the second crash took: nothing that was pending")?;
            } else {
                writeln!(f, "  the second crash took:")?;
                for line in &second.lost {
                    writeln!(f, "    - {line}")?;
                }
            }
        }
        if !self.trace.is_empty() {
            writeln!(
                f,
                "  recorded operations up to the {}crash:",
                if twice { "first " } else { "" }
            )?;
            for line in &self.trace {
                writeln!(f, "    {line}")?;
            }
        }
        if let Some(second) = &self.recovery {
            if !second.trace.is_empty() {
                writeln!(f, "  recovery's operations up to the second crash:")?;
                for line in &second.trace {
                    writeln!(f, "    {line}")?;
                }
            }
        }
        if let Some(replay) = self.replay {
            writeln!(
                f,
                "  check it again:  Outage::new().seed({}).replay({replay})",
                self.seed
            )?;
            writeln!(
                f,
                "                   (the state as first found, before it was reduced;"
            )?;
            writeln!(
                f,
                "                   add this run's model and budgets if it set any)"
            )?;
        }
        if let Some(p) = &self.kept_at {
            writeln!(f, "  device image:    {}", p.display())?;
        }
        Ok(())
    }
}

/// Why a run did not end in a [`Report`].
///
/// # Examples
///
/// ```
/// use outage::{Acks, Error};
///
/// // A workload that acknowledges nothing leaves nothing to check.
/// let error = outage::check(
///     |_dir, _acks: &mut Acks<u8>| std::io::Result::Ok(()),
///     |_dir, _acked| Ok::<(), String>(()),
/// )
/// .unwrap_err();
/// assert!(matches!(error, Error::NoAcknowledgement));
/// assert_eq!(
///     error.to_string(),
///     "outage: the workload pushed no acknowledgement; nothing to check"
/// );
/// ```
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
            Error::NoSuchState(replay) => {
                write!(f, "outage: the recorded run has no state {replay}")
            }
            Error::Unsupported(why) => write!(f, "outage: {why}"),
            Error::Io(e) => {
                // An error the harness made already says whose it is.
                let text = e.to_string();
                match text.strip_prefix("outage: ") {
                    Some(rest) => write!(f, "outage: {rest}"),
                    None => write!(f, "outage: {text}"),
                }
            }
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
    recovery: Recovery,
    backend: Backend,
}

/// Whether the check's own writes are cut by a second crash.
#[derive(Debug, Clone, Copy)]
enum Recovery {
    /// Within the backend's default budget.
    Default,
    Within(Budget),
    Off,
}

/// The default budget of crashes during recovery on the in-process backend:
/// 16 states per crash point inside recovery, 20,000 checks in all.
const RECOVERY: Budget = Budget {
    per_point: 16,
    total: 20_000,
};

/// The same on the kernel backend, where every state is a mount: 16 subsets
/// or tears per logged entry of recovery, 2,000 checks in all.
const KERNEL_RECOVERY: Budget = Budget {
    per_point: 16,
    total: 2_000,
};

const KERNEL_TAKES_NO_REPLAY: &str = concat!(
    "the kernel backend takes no replay: a failure there keeps the failing ",
    "device image instead (Failure::kept_at)"
);
const KERNEL_TAKES_NO_MODEL: &str = concat!(
    "the kernel backend takes no model: the file system decides what a crash ",
    "keeps. The block size is set on Kernel"
);
const KERNEL_TAKES_NO_BUDGET: &str = concat!(
    "the kernel backend takes no budget for the first crash: Kernel::subsets ",
    "and Kernel::tears bound it. Outage::recovery bounds the second"
);

impl Default for Outage {
    fn default() -> Self {
        Self::new()
    }
}

impl Outage {
    /// The in-process backend with [`Model::strict`], the default
    /// [`Budget`], crashes during recovery within their own default budget
    /// (see [`Outage::recovery`]) and seed 0.
    ///
    /// # Examples
    ///
    /// `workload` and `check` are those of the example on [`Outage::run`].
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<&'static str>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("value"))?;
    /// #     file.write_all(b"42")?;
    /// #     file.sync_all()?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     acks.push("value is 42");
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, _acked: &[&str]) -> Result<(), String> {
    /// #     match fs::read(dir.join("value")) {
    /// #         Ok(bytes) if bytes == b"42" => Ok(()),
    /// #         other => Err(format!("value is {other:?}")),
    /// #     }
    /// # }
    /// use outage::Outage;
    ///
    /// // The same run as `outage::check(workload, check)`.
    /// let report = Outage::new().run(workload, check).unwrap();
    /// assert_eq!(report.seed, 0);
    /// assert!(report.states_checked > 0);
    /// ```
    #[must_use]
    pub fn new() -> Self {
        Self {
            model: Model::strict(),
            budget: Budget::default(),
            seed: 0,
            replay: None,
            recovery: Recovery::Default,
            backend: Backend::InProcess,
        }
    }

    /// Sets the crash rules of the in-process backend. The kernel backend
    /// has its own on [`crate::kernel::Kernel`].
    ///
    /// # Examples
    ///
    /// The store is the one shown on [`Names`]: it syncs its file and never
    /// the directory that holds the file's name.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     file.write_all(&[7])?;
    /// #     file.sync_all()?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// use outage::{Model, Outage};
    ///
    /// // Under the default rules the name can be lost.
    /// assert!(Outage::new().run(workload, check).is_err());
    /// // Where any sync makes earlier name changes durable, it cannot.
    /// let ordered = Outage::new().model(Model::ordered());
    /// assert!(ordered.run(workload, check).is_ok());
    /// ```
    #[must_use]
    pub fn model(mut self, model: Model) -> Self {
        self.model = model;
        self
    }

    /// Sets how many states of the workload are checked (in-process
    /// backend; on the kernel backend see `Kernel::subsets` and
    /// `Kernel::tears`).
    ///
    /// # Examples
    ///
    /// ```
    /// use std::{io::Write, path::Path};
    /// use outage::{Acks, Budget, Outage, fs};
    ///
    /// // Four blocks written and never synced: a crash keeps any of them.
    /// fn workload(dir: &Path, acks: &mut Acks<&'static str>) -> std::io::Result<()> {
    ///     let mut log = fs::File::create(dir.join("log"))?;
    ///     fs::File::open(dir)?.sync_all()?;
    ///     acks.push("the log exists");
    ///     log.write_all(&[1; 2048])?;
    ///     Ok(())
    /// }
    ///
    /// fn check(dir: &Path, _acked: &[&str]) -> Result<(), &'static str> {
    ///     match fs::metadata(dir.join("log")) {
    ///         Ok(_) => Ok(()),
    ///         Err(_) => Err("the log is gone"),
    ///     }
    /// }
    ///
    /// let sample = Outage::new()
    ///     .budget(Budget::new(4, 1_000))
    ///     .run(workload, check)
    ///     .unwrap();
    /// let every = Outage::new()
    ///     .budget(Budget::exhaustive())
    ///     .run(workload, check)
    ///     .unwrap();
    /// assert!(!sample.exhaustive && every.exhaustive);
    /// assert!(sample.states_checked < every.states_checked);
    /// ```
    #[must_use]
    pub fn budget(mut self, budget: Budget) -> Self {
        self.budget = budget;
        self
    }

    /// Sets the seed of the random states. The same recorded operations and
    /// the same seed give the same states in the same order.
    ///
    /// # Examples
    ///
    /// `workload` and `check` are those of the example on [`Outage::run`].
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<&'static str>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("value"))?;
    /// #     file.write_all(b"42")?;
    /// #     file.sync_all()?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     acks.push("value is 42");
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, _acked: &[&str]) -> Result<(), String> {
    /// #     match fs::read(dir.join("value")) {
    /// #         Ok(bytes) if bytes == b"42" => Ok(()),
    /// #         other => Err(format!("value is {other:?}")),
    /// #     }
    /// # }
    /// use outage::Outage;
    ///
    /// let report = Outage::new().seed(7).run(workload, check).unwrap();
    /// assert_eq!(report.seed, 7);
    /// // The same seed gives the same run.
    /// assert_eq!(report, Outage::new().seed(7).run(workload, check).unwrap());
    /// ```
    #[must_use]
    pub fn seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    /// Checks only the one state a [`Failure`] named, instead of exploring
    /// (in-process backend). Use the seed the failure printed, and the
    /// model and budgets of the run that failed.
    ///
    /// The state is the one the run first found, before its losses were
    /// reduced to the ones that matter, so its report can list more of
    /// them than the first failure did.
    ///
    /// # Examples
    ///
    /// The failing run is the one shown on [`Failure`]: a store that
    /// acknowledges a byte it never synced.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     let mut file = fs::File::create(dir.join("byte"))?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     file.write_all(&[7])?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match fs::read(dir.join("byte")) {
    /// #         Ok(bytes) if bytes == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// use outage::{Error, Outage};
    ///
    /// let Err(Error::Failed(failure)) = outage::check(workload, check) else {
    ///     panic!("the lost byte was not caught");
    /// };
    /// let replay = failure.replay().expect("an in-process run names the state");
    /// // One state is checked, and it fails the same way.
    /// let Err(Error::Failed(again)) = Outage::new().replay(replay).run(workload, check) else {
    ///     panic!("the state passed when checked alone");
    /// };
    /// assert_eq!(again.message(), failure.message());
    /// ```
    #[must_use]
    pub fn replay(mut self, replay: Replay) -> Self {
        self.replay = Some(replay);
        self
    }

    /// Sets how many states of a second crash, during recovery, are
    /// checked.
    ///
    /// When the check passes on a crash state, the operations it did there
    /// are the store's recovery, and they were recorded like the workload's.
    /// outage cuts them too: at each of recovery's own writes, length
    /// changes and name changes it builds the states a second crash could
    /// leave, and runs the check again on each, with the same
    /// acknowledgements. A check that only reads has nothing to cut and
    /// costs nothing more.
    ///
    /// `budget.per_point()` bounds the states at one crash point inside
    /// recovery. `budget.total()` bounds these checks over the whole run,
    /// and is spread evenly over the workload's crash states: when one
    /// state's share does not cover all of its second crashes, a seeded
    /// sample of them is checked. The default is 16 per point and 20,000 in
    /// all. One level only: the recovery after the second crash is not cut
    /// again.
    ///
    /// The kernel backend does the same with a second log: each state that
    /// passes is mounted through a `log-writes` target of its own, and what
    /// the check writes there, once the mount has finished, is cut like the
    /// workload's writes. `per_point` bounds the subsets and tears at one
    /// logged entry. The default there is 16 and 2,000, since every state
    /// is a device image and a mount.
    ///
    /// ```
    /// use outage::{Budget, Outage};
    ///
    /// let every = Outage::new()
    ///     .budget(Budget::exhaustive())
    ///     .recovery(Budget::exhaustive());
    /// # let _ = every;
    /// ```
    #[must_use]
    pub fn recovery(mut self, budget: Budget) -> Self {
        self.recovery = Recovery::Within(budget);
        self
    }

    /// Turns crashes during recovery off: the check runs once per crash
    /// state of the workload and its own writes are not cut.
    ///
    /// # Examples
    ///
    /// The store is the one shown on [`RecoveryCrash`]: its recovery empties
    /// its journal before it syncs the data.
    ///
    /// ```
    /// # use std::{io::Write, path::Path};
    /// # use outage::{Acks, fs};
    /// # fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    /// #     fs::File::create(dir.join("data"))?.sync_all()?;
    /// #     let mut journal = fs::File::create(dir.join("journal"))?;
    /// #     journal.write_all(&[7])?;
    /// #     journal.sync_all()?;
    /// #     fs::File::open(dir)?.sync_all()?;
    /// #     acks.push(7);
    /// #     Ok(())
    /// # }
    /// # fn recover(dir: &Path) -> std::io::Result<Vec<u8>> {
    /// #     let journal = fs::read(dir.join("journal"))?;
    /// #     if !journal.is_empty() {
    /// #         let mut data = fs::File::create(dir.join("data"))?;
    /// #         data.write_all(&journal)?;
    /// #         fs::File::create(dir.join("journal"))?.sync_all()?;
    /// #         data.sync_all()?;
    /// #     }
    /// #     fs::read(dir.join("data"))
    /// # }
    /// # fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    /// #     match recover(dir) {
    /// #         Ok(found) if found == acked => Ok(()),
    /// #         _ => Err("the byte is gone"),
    /// #     }
    /// # }
    /// use outage::Outage;
    ///
    /// // The bug shows only when recovery itself is cut.
    /// assert!(Outage::new().run(workload, check).is_err());
    /// let report = Outage::new()
    ///     .without_recovery_crashes()
    ///     .run(workload, check)
    ///     .unwrap();
    /// assert_eq!(report.recovery_states_checked, 0);
    /// assert!(!report.recovery_exhaustive);
    /// ```
    #[must_use]
    pub fn without_recovery_crashes(mut self) -> Self {
        self.recovery = Recovery::Off;
        self
    }

    /// Runs on the Linux kernel backend instead: a real file system on a
    /// `dm-log-writes` device. See [`crate::kernel`].
    ///
    /// The file system decides what a crash keeps there, so this backend
    /// takes no [`model`](Self::model), no [`budget`](Self::budget) and no
    /// [`replay`](Self::replay): a run with one of them set to anything
    /// but its default stops with [`Error::Unsupported`]. Its own limits
    /// are on [`Kernel`](crate::kernel::Kernel). [`seed`](Self::seed),
    /// [`recovery`](Self::recovery) and
    /// [`without_recovery_crashes`](Self::without_recovery_crashes) apply
    /// to both backends.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::{Outage, kernel::Kernel};
    ///
    /// let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage");
    /// // Nothing is set up or mounted until `run`, which needs Linux and root.
    /// let test = Outage::new().kernel(kernel);
    /// # let _ = test;
    /// ```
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
    /// The check can run twice on what is almost the same disk: once on a
    /// crash state, and again on that state after a second crash cut the
    /// writes of the first run (see [`Outage::recovery`]). It must not
    /// treat traces of its own earlier, interrupted run as damage.
    ///
    /// Both closures must join the threads they start before they return.
    /// Every crash state is put at the directory the workload ran in, so a
    /// thread left running (a flusher, a compaction) keeps reaching that
    /// path and its writes land in whichever state is being checked. A
    /// handle from before the crash is cut off and fails; a path is not.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::{io::Write, path::Path};
    /// use outage::{Acks, Model, Outage, fs};
    ///
    /// fn workload(dir: &Path, acks: &mut Acks<&'static str>) -> std::io::Result<()> {
    ///     let mut file = fs::File::create(dir.join("value"))?;
    ///     file.write_all(b"42")?;
    ///     file.sync_all()?;
    ///     fs::File::open(dir)?.sync_all()?;
    ///     acks.push("value is 42");
    ///     Ok(())
    /// }
    ///
    /// fn check(dir: &Path, _acked: &[&str]) -> Result<(), String> {
    ///     match fs::read(dir.join("value")) {
    ///         Ok(bytes) if bytes == b"42" => Ok(()),
    ///         other => Err(format!("value is {other:?}")),
    ///     }
    /// }
    ///
    /// // The same two functions go to both runs.
    /// for model in [Model::strict(), Model::ordered()] {
    ///     let report = Outage::new().model(model).run(workload, check).unwrap();
    ///     assert!(report.states_checked > 0);
    /// }
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] with the first failing state; the other variants
    /// when the run could not be judged at all. On the kernel backend a
    /// [`model`](Self::model), a [`budget`](Self::budget) or a
    /// [`replay`](Self::replay) is [`Error::Unsupported`]: that backend
    /// would ignore it, and the run would look like it had not.
    pub fn run<A, W, C, EW, EC>(&self, workload: W, check: C) -> Result<Report, Error>
    where
        W: FnOnce(&Path, &mut Acks<A>) -> Result<(), EW>,
        C: Fn(&Path, &[A]) -> Result<(), EC>,
        EW: fmt::Display,
        EC: fmt::Display,
    {
        match &self.backend {
            Backend::InProcess => self.run_in_process(workload, check),
            Backend::Kernel(kernel) => {
                // A setting this backend cannot honour is a mistake in the
                // test, and a run that ignored it would look like a pass.
                if self.replay.is_some() {
                    return Err(Error::Unsupported(KERNEL_TAKES_NO_REPLAY));
                }
                if self.model != Model::default() {
                    return Err(Error::Unsupported(KERNEL_TAKES_NO_MODEL));
                }
                if self.budget != Budget::default() {
                    return Err(Error::Unsupported(KERNEL_TAKES_NO_BUDGET));
                }
                let recovery = match self.recovery {
                    Recovery::Default => Some(KERNEL_RECOVERY),
                    Recovery::Within(budget) => Some(budget),
                    Recovery::Off => None,
                };
                crate::kernel::run(kernel, self.seed, recovery, workload, check)
            }
        }
    }

    fn recovery_in_process(&self) -> Option<Budget> {
        match self.recovery {
            Recovery::Default => Some(RECOVERY),
            Recovery::Within(budget) => Some(budget),
            Recovery::Off => None,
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
            check_tree(&root, last, &acks, &check)
                .0
                .map_err(Error::CheckFailsWithoutCrash)?;
        }

        let mut pending = Pending::new(Tree::empty());
        let mut passed = 0usize;
        let mut seen: HashSet<(usize, u128)> = HashSet::new();
        let planned = planned(&events, &self.model, self.budget);
        let mut quotas = Quotas::new(&planned, self.seed);
        let mut cuts = match (self.replay, self.recovery_in_process()) {
            (None, Some(budget)) => Some(Cuts {
                budget,
                left: budget.total,
                planned_left: quotas.states,
                tried: 0,
                fresh: 0,
                rng: Rng::new(self.seed ^ 0x5EC0_4D5C_4A54_C0DE),
                seen: HashSet::new(),
            }),
            _ => None,
        };
        let mut report = Report {
            operations: events.len(),
            acknowledgements: acks.len(),
            crash_points: 0,
            crash_points_skipped: 0,
            states_checked: 0,
            duplicates_skipped: 0,
            exhaustive: true,
            seed: self.seed,
            recovery_crash_points: 0,
            recovery_states_checked: 0,
            recovery_exhaustive: cuts.is_some(),
        };
        for (point, event) in events.iter().enumerate() {
            pending.advance(point, event, &self.model);
            if matches!(event.op, Op::Ack) {
                passed += 1;
            }
            if passed == 0 {
                continue;
            }
            let quota = quotas.next(
                planned.get(point).copied().unwrap_or(0),
                self.budget.total.saturating_sub(report.states_checked),
            );
            if self.replay.is_some_and(|r| r.point != point) {
                continue;
            }
            if quota == 0 && self.replay.is_none() {
                // The total is smaller than the crash points there are.
                report.crash_points_skipped += 1;
                report.exhaustive = false;
                report.recovery_exhaustive = false;
                continue;
            }
            report.crash_points += 1;
            let mut here = 0usize;
            let slots = pending.slots(&self.model);
            let plan = explore::plan(
                &pending,
                &slots,
                self.budget.per_point,
                self.seed ^ (point as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15),
            );
            report.exhaustive &= plan.complete;
            let acked = acks.get(..passed).unwrap_or(&acks);
            let run = |tree: Tree| check_tree(&root, tree, acked, &check);
            let at = At {
                events: &events,
                pending: &pending,
                slots: &slots,
                point,
                passed,
                check: &run,
            };
            if let Some(replay) = self.replay {
                return self.replay_one(&at, &plan, replay, report);
            }
            // Every state is planned and the quota is short of them: taken
            // in counting order, the states checked would all be ones where
            // the last files and the names kept nothing. Nothing kept and
            // everything kept go first, then the rest as the seed has it.
            let total = plan.len();
            let shuffle = (plan.complete && quota < total).then(|| {
                explore::Shuffle::new(
                    total as u128,
                    self.seed ^ (point as u64).wrapping_mul(0xD6E8_FEB8_6659_FD93),
                )
            });
            let turns = if shuffle.is_some() { total + 2 } else { total };
            // Everything kept is not the last state by number: the largest
            // length choice of a growing file is a length inside its last
            // write.
            let full: Vec<u32> = slots.iter().map(Slot::full).collect();
            let everything = plan.number_of(&full).unwrap_or(total - 1);
            for turn in 0..turns {
                let state = match (&shuffle, turn) {
                    (None, _) | (Some(_), 0) => turn,
                    (Some(_), 1) => everything,
                    (Some(shuffle), _) => shuffle.at(turn as u128 - 2) as usize,
                };
                // The two that went first are not taken a second time.
                let again = match turn {
                    0 => false,
                    1 => state == 0,
                    _ => state == 0 || state == everything,
                };
                if shuffle.is_some() && again {
                    continue;
                }
                let Some(digits) = plan.get(state) else {
                    break;
                };
                let digits = &digits;
                if let Some(cuts) = cuts.as_mut() {
                    cuts.tried();
                }
                let tree = pending.image(&self.model, &slots, digits);
                let key = (passed, tree.digest());
                if seen.contains(&key) {
                    report.duplicates_skipped += 1;
                    continue;
                }
                if here >= quota {
                    // This crash point's share of the total is spent; the
                    // rest goes to the points after it. The state is not
                    // marked as seen: nobody checked it, and a later crash
                    // point that reaches the same disk still has to.
                    report.exhaustive = false;
                    report.recovery_exhaustive = false;
                    break;
                }
                let _ = seen.insert(key);
                here += 1;
                // Only a state that is checked takes a share of the second
                // crashes: one given to a duplicate would be lost.
                let checks_left = self.budget.total.saturating_sub(report.states_checked);
                let share = cuts.as_mut().map_or(0, |cuts| cuts.share(checks_left));
                report.states_checked += 1;
                let base = cuts.is_some().then(|| tree.clone());
                let (outcome, recovery) = run(tree);
                if let Err(message) = outcome {
                    let fails =
                        |digits: &[u32]| run(pending.image(&self.model, &slots, digits)).0.err();
                    let (digits, message) = reduce(&slots, digits.clone(), message, fails);
                    let tree = pending.image(&self.model, &slots, &digits);
                    return Err(Error::Failed(Box::new(self.failure(
                        &at,
                        &digits,
                        message,
                        Replay::new(point, state),
                        tree,
                        None,
                    ))));
                }
                let (Some(cuts), Some(base)) = (cuts.as_mut(), base) else {
                    continue;
                };
                let found = self.cut_recovery(
                    cuts,
                    &mut report,
                    &at,
                    &seen,
                    &base,
                    &recovery,
                    share,
                    state,
                );
                if let Some(cut) = found {
                    return Err(Error::Failed(Box::new(
                        self.twice(&at, digits, state, &recovery, cut),
                    )));
                }
            }
        }
        report.recovery_exhaustive &= report.exhaustive;
        match self.replay {
            Some(r) => Err(Error::NoSuchState(r)),
            None => Ok(report),
        }
    }

    /// Checks the one state `replay` names at this crash point.
    fn replay_one(
        &self,
        at: &At<'_>,
        plan: &explore::Plan,
        replay: Replay,
        mut report: Report,
    ) -> Result<Report, Error> {
        let digits = &plan.get(replay.state).ok_or(Error::NoSuchState(replay))?;
        let tree = at.pending.image(&self.model, at.slots, digits);
        report.states_checked = 1;
        report.exhaustive = false;
        let (outcome, recovery) = (at.check)(tree.clone());
        if let Err(message) = outcome {
            return Err(Error::Failed(Box::new(self.failure(
                at,
                digits,
                message,
                Replay::new(replay.point, replay.state),
                tree,
                None,
            ))));
        }
        let Some((point, state)) = replay.recovery else {
            return Ok(report);
        };
        // The second crash: recovery just ran on the first state; cut it.
        let cut_at = recovery
            .get(point)
            .filter(|e| matches!(e.op, Op::File { .. } | Op::Name(_)))
            .ok_or(Error::NoSuchState(replay))?;
        let mut pending = Pending::new(tree);
        for (q, event) in recovery.iter().enumerate().take(point + 1) {
            pending.advance(q, event, &self.model);
        }
        let slots = pending.slots(&self.model);
        let second = explore::plan(
            &pending,
            &slots,
            self.recovery_in_process().unwrap_or(RECOVERY).per_point,
            second_seed(self.seed, replay.point, replay.state, point),
        );
        let second_digits = &second.get(state).ok_or(Error::NoSuchState(replay))?;
        let second_tree = pending.image(&self.model, &slots, second_digits);
        report.recovery_crash_points = 1;
        report.recovery_states_checked = 1;
        match (at.check)(second_tree.clone()).0 {
            Ok(()) => Ok(report),
            Err(message) => {
                let (lost, trace) = describe(
                    &recovery,
                    &pending,
                    &slots,
                    second_digits,
                    point,
                    "recovery operation",
                );
                let crash = RecoveryCrash {
                    point,
                    operations: recovery.len(),
                    at: cut_at.what.clone(),
                    lost,
                    trace,
                };
                Err(Error::Failed(Box::new(self.failure(
                    at,
                    digits,
                    message,
                    replay,
                    second_tree,
                    Some(crash),
                ))))
            }
        }
    }

    /// Cuts the recovery the check did on `base`, a crash state of the
    /// workload that passed: checks the states of a second crash, within
    /// `share` checks. Returns the first that fails, reduced.
    #[allow(clippy::too_many_arguments)]
    fn cut_recovery(
        &self,
        cuts: &mut Cuts,
        report: &mut Report,
        at: &At<'_>,
        seen: &HashSet<(usize, u128)>,
        base: &Tree,
        recovery: &[Event],
        share: usize,
        state: usize,
    ) -> Option<Cut> {
        // Recovery's crash points: after each operation that changes the
        // disk. A crash just after a sync leaves nothing that a crash at
        // the point before it could not.
        let cuts_something = |event: &Event| matches!(event.op, Op::File { .. } | Op::Name(_));
        if share == 0 || cuts.left == 0 {
            // Nothing may be checked here, so nothing is built. Whether a
            // state would have been new is not looked into.
            if recovery.iter().any(cuts_something) {
                report.recovery_exhaustive = false;
            }
            return None;
        }
        // First how many states a second crash has at each point. Nothing
        // of a point is kept but that number: a recovery that writes a few
        // megabytes has hundreds of points, and each one's pending state is
        // as large as what recovery wrote.
        let plan_at = |pending: &Pending, slots: &[Slot], q: usize| {
            explore::plan(
                pending,
                slots,
                cuts.budget.per_point,
                second_seed(self.seed, at.point, state, q),
            )
        };
        let mut sizes: Vec<usize> = Vec::new();
        let mut complete = true;
        {
            let mut pending = Pending::new(base.clone());
            for (q, event) in recovery.iter().enumerate() {
                pending.advance(q, event, &self.model);
                if !cuts_something(event) {
                    continue;
                }
                // A recovery that writes thousands of times without a sync
                // has as many points, and building the choices at each one
                // from everything pending is the square of that. Past the
                // first few writes the number is known without them.
                let (size, all) = match explore::plan_size_if_known(&pending, cuts.budget.per_point)
                {
                    Some(known) => known,
                    None => {
                        let slots = pending.slots(&self.model);
                        let plan = plan_at(&pending, &slots, q);
                        (plan.len(), plan.complete)
                    }
                };
                complete &= all;
                sizes.push(size);
            }
        }
        if sizes.is_empty() {
            return None;
        }
        // The second crashes are numbered through, point after point, and
        // never listed: a recovery that writes forty blocks has more of
        // them than fit in memory. When there are more than this state's
        // share, the seed picks the order they are taken in.
        let total: u128 = sizes.iter().map(|n| *n as u128).sum();
        let shuffle = (total > share as u128).then(|| {
            explore::Shuffle::new(total, second_seed(self.seed, at.point, state, usize::MAX))
        });
        let place = |number: u128| -> Option<(usize, usize)> {
            let mut left = shuffle.as_ref().map_or(number, |s| s.at(number));
            for (i, here) in sizes.iter().enumerate() {
                let here = *here as u128;
                if left < here {
                    return Some((i, left as usize));
                }
                left -= here;
            }
            None
        };
        let mut visited = vec![false; sizes.len()];
        let mut spent = 0usize;
        let mut found = None;
        let mut number = 0u128;
        'batches: while number < total {
            // The next few, put in the order recovery reaches them, so that
            // one walk through recovery builds every one of them.
            let room = share.saturating_sub(spent).min(cuts.left);
            let take = match shuffle {
                Some(_) => (room as u128).saturating_mul(2).max(16),
                None => total,
            }
            .min(total - number);
            let mut wanted: Vec<(usize, usize)> =
                (number..number + take).filter_map(&place).collect();
            number += take;
            wanted.sort_unstable();
            let mut wanted = wanted.into_iter().peekable();
            let mut pending = Pending::new(base.clone());
            let mut next = 0usize;
            for (q, event) in recovery.iter().enumerate() {
                if wanted.peek().is_none() {
                    break;
                }
                pending.advance(q, event, &self.model);
                if !cuts_something(event) {
                    continue;
                }
                let here = next;
                next += 1;
                if wanted.peek().is_none_or(|w| w.0 != here) {
                    continue;
                }
                let slots = pending.slots(&self.model);
                let plan = plan_at(&pending, &slots, q);
                if let Some(v) = visited.get_mut(here) {
                    *v = true;
                }
                while let Some((_, s)) = wanted.next_if(|w| w.0 == here) {
                    let Some(digits) = plan.get(s) else {
                        continue;
                    };
                    let digits = &digits;
                    let tree = pending.image(&self.model, &slots, digits);
                    let key = (at.passed, tree.digest());
                    if seen.contains(&key) || cuts.seen.contains(&key) {
                        continue;
                    }
                    if spent >= share || cuts.left == 0 {
                        complete = false;
                        break 'batches;
                    }
                    let _ = cuts.seen.insert(key);
                    spent += 1;
                    cuts.left -= 1;
                    report.recovery_states_checked += 1;
                    let Err(message) = (at.check)(tree).0 else {
                        continue;
                    };
                    let fails = |digits: &[u32]| {
                        (at.check)(pending.image(&self.model, &slots, digits))
                            .0
                            .err()
                    };
                    let (digits, message) = reduce(&slots, digits.clone(), message, fails);
                    found = Some(Cut {
                        point: q,
                        state: s,
                        digits,
                        message,
                        pending: pending.clone(),
                        slots: slots.clone(),
                    });
                    break 'batches;
                }
            }
        }
        report.recovery_crash_points += visited.iter().filter(|v| **v).count();
        if !complete {
            report.recovery_exhaustive = false;
        }
        found
    }

    /// Runs the check on the workload crash state `first`. When it passes
    /// and recovery starts with the same operations as `like`, returns
    /// recovery's pending state after them and the choices a crash has
    /// there.
    fn recut(&self, at: &At<'_>, first: &[u32], like: &[Event]) -> Option<(Pending, Vec<Slot>)> {
        let base = at.pending.image(&self.model, at.slots, first);
        let (outcome, recovery) = (at.check)(base.clone());
        let same = outcome.is_ok()
            && recovery.len() >= like.len()
            && recovery.iter().zip(like).all(|(a, b)| a.what == b.what);
        if !same {
            return None;
        }
        let mut pending = Pending::new(base);
        for (q, event) in recovery.iter().enumerate().take(like.len()) {
            pending.advance(q, event, &self.model);
        }
        let slots = pending.slots(&self.model);
        Some((pending, slots))
    }

    /// The failure of a second crash. Restores what the first crash took as
    /// far as recovery still does the same operations and the same second
    /// crash still fails, then describes both crashes.
    fn twice(
        &self,
        at: &At<'_>,
        digits: &[u32],
        state: usize,
        recovery: &[Event],
        cut: Cut,
    ) -> Failure {
        let like = recovery.get(..=cut.point).unwrap_or(recovery);
        let fits = |slots: &[Slot]| {
            slots.len() == cut.digits.len()
                && slots.iter().zip(&cut.digits).all(|(s, d)| *d < s.radix())
        };
        let again = |first: &[u32]| -> Option<String> {
            let (pending, slots) = self.recut(at, first, like)?;
            if !fits(&slots) {
                return None;
            }
            (at.check)(pending.image(&self.model, &slots, &cut.digits))
                .0
                .err()
        };
        let (first, message) = reduce(at.slots, digits.to_vec(), cut.message.clone(), again);
        let (pending, slots) = self
            .recut(at, &first, like)
            .filter(|(_, slots)| fits(slots))
            .unwrap_or((cut.pending, cut.slots));
        let tree = pending.image(&self.model, &slots, &cut.digits);
        let (lost, trace) = describe(
            recovery,
            &pending,
            &slots,
            &cut.digits,
            cut.point,
            "recovery operation",
        );
        let crash = RecoveryCrash {
            point: cut.point,
            operations: recovery.len(),
            at: recovery
                .get(cut.point)
                .map(|e| e.what.clone())
                .unwrap_or_default(),
            lost,
            trace,
        };
        self.failure(
            at,
            &first,
            message,
            Replay::new(at.point, state).during_recovery(cut.point, cut.state),
            tree,
            Some(crash),
        )
    }

    fn failure(
        &self,
        at: &At<'_>,
        digits: &[u32],
        message: String,
        replay: Replay,
        tree: Tree,
        recovery: Option<RecoveryCrash>,
    ) -> Failure {
        let (lost, trace) = describe(
            at.events,
            at.pending,
            at.slots,
            digits,
            at.point,
            "operation",
        );
        let names = match self.model.names() {
            Names::Strict => "a name is durable when its directory is synced",
            Names::Ordered => "names are durable in order at any sync",
            Names::Unordered => {
                "a name is durable when its directory is synced, and pending names reach the \
                 disk in any order"
            }
        };
        Failure {
            message,
            point: at.point,
            operations: at.events.len(),
            at: at
                .events
                .get(at.point)
                .map(|e| e.what.clone())
                .unwrap_or_default(),
            acknowledged: at.passed,
            lost,
            trace,
            replay: Some(replay),
            seed: self.seed,
            rules: format!(
                "{}-byte blocks; {names}{}",
                self.model.block_size(),
                if self.model.stale_bytes() {
                    "; a file that grew can show stale bytes"
                } else {
                    ""
                }
            ),
            image: Some(Image { tree }),
            kept_at: None,
            recovery,
        }
    }
}

/// One crash point of the workload, and what checking a state there needs.
struct At<'a> {
    events: &'a [Event],
    pending: &'a Pending,
    slots: &'a [Slot],
    point: usize,
    /// Acknowledgements pushed up to this point.
    passed: usize,
    /// Runs the check on a disk with those acknowledgements: its verdict,
    /// and the operations it did on the disk.
    check: &'a dyn Fn(Tree) -> (Result<(), String>, Vec<Event>),
}

/// The budget of second crashes, spread over the run.
struct Cuts {
    budget: Budget,
    /// Checks left.
    left: usize,
    /// An upper bound of the workload crash states still to be planned.
    planned_left: u128,
    /// Planned states looked at so far, and how many of them were new.
    tried: u64,
    fresh: u64,
    rng: Rng,
    /// States checked after a second crash, with their acknowledgements.
    seen: HashSet<(usize, u128)>,
}

impl Cuts {
    /// One more planned state was looked at, new or not.
    fn tried(&mut self) {
        self.tried = self.tried.saturating_add(1);
        self.planned_left = self.planned_left.saturating_sub(1);
    }

    /// The share of the checks left for a workload crash state that is new
    /// and about to be checked: an even split over the new states still
    /// expected, the remainder handed out by the seed. `checks_left` is how
    /// many states the workload's own budget still allows, this one
    /// included.
    ///
    /// Many planned states are duplicates of ones already checked, and get
    /// no share. So the states still to come are counted as new in the
    /// proportion the ones so far were.
    fn share(&mut self, checks_left: usize) -> usize {
        self.fresh = self.fresh.saturating_add(1);
        let coming = self.planned_left.saturating_mul(u128::from(self.fresh))
            / u128::from(self.tried.max(1));
        let states = coming
            .saturating_add(1)
            .min(checks_left.max(1) as u128)
            .min(usize::MAX as u128) as usize;
        let mut share = self.left / states;
        let extra = (self.left % states) as u64;
        if self.rng.below(states as u64) < extra {
            share = share.saturating_add(1);
        }
        share
    }
}

/// A second crash that fails the check.
struct Cut {
    /// The crash point among recovery's operations.
    point: usize,
    /// The state's number at that point, as first found.
    state: usize,
    /// Its choices, reduced.
    digits: Vec<u32>,
    message: String,
    pending: Pending,
    slots: Vec<Slot>,
}

/// The seed of the states of a second crash after recovery operation `q`,
/// for the workload state `state` at `point`.
fn second_seed(seed: u64, point: usize, state: usize, q: usize) -> u64 {
    let a = Rng::new(seed ^ (point as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)).next();
    let b = Rng::new(a ^ (state as u64).wrapping_mul(0xC2B2_AE3D_27D4_EB4F)).next();
    b ^ (q as u64).wrapping_mul(0x1656_67B1_9E37_79F9)
}

/// For each recorded operation, an upper bound of the crash states planned
/// just after it within `budget.per_point`: zero before the first
/// acknowledgement.
fn planned(events: &[Event], model: &Model, budget: Budget) -> Vec<usize> {
    let mut pending = Pending::new(Tree::empty());
    let mut acknowledged = false;
    let mut planned = Vec::with_capacity(events.len());
    for (point, event) in events.iter().enumerate() {
        pending.advance(point, event, model);
        acknowledged |= matches!(event.op, Op::Ack);
        planned.push(if !acknowledged {
            0
        } else if budget.per_point > 0 && pending.writes_at_least(budget.per_point) {
            // More states than the budget takes at one point, without
            // building the choices to count them.
            budget.per_point
        } else {
            let here = explore::count(&pending.slots(model)).min(budget.per_point as u128);
            usize::try_from(here).unwrap_or(usize::MAX)
        });
    }
    planned
}

/// Hands the budget's total out over the crash points, so that a total
/// smaller than the states there are is spent along the whole record and
/// not on its first crash points alone.
struct Quotas {
    /// Crash points not handed a quota yet.
    points: usize,
    /// The states planned at those points.
    states: u128,
    rng: Rng,
}

impl Quotas {
    fn new(planned: &[usize], seed: u64) -> Self {
        Self {
            points: planned.iter().filter(|n| **n > 0).count(),
            states: planned.iter().map(|n| *n as u128).sum(),
            rng: Rng::new(seed ^ 0x51A7_E5F0_0D5E_ED01),
        }
    }

    /// How many states the next crash point may check, of the `left` the
    /// total still allows: all of its `planned` ones when the total covers
    /// what is ahead; otherwise its share by size, and at least one while
    /// there is one for every point ahead. When there is not, the seed
    /// picks the points that get one.
    fn next(&mut self, planned: usize, left: usize) -> usize {
        if planned == 0 {
            return 0;
        }
        let (points, states) = (self.points.max(1), self.states.max(1));
        self.points = self.points.saturating_sub(1);
        self.states = self.states.saturating_sub(planned as u128);
        if left as u128 >= states {
            return planned;
        }
        if left < points {
            return usize::from(self.rng.below(points as u64) < left as u64);
        }
        let share = (planned as u128).saturating_mul(left as u128) / states;
        let spare = left - (points - 1);
        usize::try_from(share).unwrap_or(usize::MAX).clamp(1, spare)
    }
}

/// What a crash just after operation `point` took, one line each, and the
/// operations up to it with what became of them.
fn describe(
    events: &[Event],
    pending: &Pending,
    slots: &[Slot],
    digits: &[u32],
    point: usize,
    label: &str,
) -> (Vec<String>, Vec<String>) {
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
            (Op::SyncFailed { .. }, None) => "",
            (Op::SyncFailed { .. }, Some("kept")) => "what it dropped had reached the disk",
            (Op::SyncFailed { .. }, Some(_)) => "what it dropped is LOST",
            (_, None) if pending.dropped_events.contains(&index) => "dropped by the failed sync",
            (_, None) => "durable",
            (_, Some("kept")) => "pending, reached the disk",
            (_, Some(f)) if f.starts_with("torn") => "pending, TORN",
            (_, Some(_)) => "pending, LOST",
        };
        if let Some(fate) = fate.filter(|f| *f != "kept") {
            lost.push(format!("{label} {index}: {} ({fate})", event.what));
        }
        if index >= first {
            trace.push(format!("{index:>4}  {:<44} {status}", event.what));
        }
    }
    (lost, trace)
}

/// Runs the check on one crash state mounted at `root`: its verdict, and
/// the operations it did on the disk.
fn check_tree<A, C, EC>(
    root: &Path,
    tree: Tree,
    acked: &[A],
    check: &C,
) -> (Result<(), String>, Vec<Event>)
where
    C: Fn(&Path, &[A]) -> Result<(), EC>,
    EC: fmt::Display,
{
    let mount = Mount::new(root.to_path_buf(), tree);
    let verdict = guarded(root, acked, check);
    let events = mount.0.take_events();
    drop(mount);
    (verdict, events)
}

/// Runs the check once. Its error, or its panic, as text.
pub(crate) fn guarded<A, C, EC>(dir: &Path, acked: &[A], check: &C) -> Result<(), String>
where
    C: Fn(&Path, &[A]) -> Result<(), EC>,
    EC: fmt::Display,
{
    // Failpoints are for the workload: none fires while the check runs.
    let _quiet = crate::failpoint::quiet();
    match catch_unwind(AssertUnwindSafe(|| check(dir, acked))) {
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

/// How many times a reduction may run the check.
const REDUCTION_CHECKS: usize = 512;

/// Restores what the crash took, keeping each restoration that still fails:
/// first a whole file at a time, then the remaining losses in halves, and
/// again until a pass over them restores nothing. What is left are losses
/// none of which can be restored on its own, unless the check ran
/// [`REDUCTION_CHECKS`] times first.
fn reduce(
    slots: &[Slot],
    mut digits: Vec<u32>,
    mut message: String,
    fails: impl Fn(&[u32]) -> Option<String>,
) -> (Vec<u32>, String) {
    let mut checks = 0usize;
    // Restores the choices `which`; `true` when the state still fails
    // (and is kept) or there was nothing to restore.
    let mut attempt = |digits: &mut Vec<u32>, message: &mut String, which: &[usize]| -> bool {
        if which.iter().all(|s| digits[*s] == slots[*s].plain()) {
            return true;
        }
        if checks >= REDUCTION_CHECKS {
            return false;
        }
        checks += 1;
        let mut trial = digits.clone();
        for s in which {
            trial[*s] = slots[*s].plain();
        }
        match fails(&trial) {
            Some(m) => {
                *digits = trial;
                *message = m;
                true
            }
            None => false,
        }
    };
    let mut by_file: BTreeMap<u64, Vec<usize>> = BTreeMap::new();
    for (s, slot) in slots.iter().enumerate() {
        if let Slot::Block { file, .. } | Slot::Len { file, .. } = slot {
            by_file.entry(*file).or_default().push(s);
        }
    }
    for group in by_file.values() {
        let _ = attempt(&mut digits, &mut message, group);
    }
    loop {
        let lost: Vec<usize> = (0..slots.len())
            .filter(|s| digits[*s] != slots[*s].plain())
            .collect();
        // Halves: a run of losses that do not matter goes in one check, and
        // one that matters is found in about log2 of them.
        let mut ranges = vec![(0, lost.len())];
        while let Some((from, to)) = ranges.pop() {
            let Some(which) = lost.get(from..to).filter(|w| !w.is_empty()) else {
                continue;
            };
            if !attempt(&mut digits, &mut message, which) && which.len() > 1 {
                let middle = from + which.len() / 2;
                ranges.push((middle, to));
                ranges.push((from, middle));
            }
        }
        // A loss that mattered while another was still there may not
        // matter now: go again while a pass restores something.
        let left = (0..slots.len())
            .filter(|s| digits[*s] != slots[*s].plain())
            .count();
        if left == lost.len() || left == 0 {
            break;
        }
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
        let mut inside: &[(u32, u64)] = &[];
        let mut stale = false;
        for (slot, digit) in slots.iter().zip(digits) {
            match slot {
                Slot::Stale { file: f } if f == file => stale = *digit == 1,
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
                    inside: i,
                } if f == file => {
                    len_digit = Some(*digit);
                    len_after = after;
                    lens = l;
                    inside = i;
                }
                _ => {}
            }
        }
        // The operations whose length the file kept: those up to the last
        // one that gives the chosen length.
        // A length inside one write: the file ends part-way through that
        // write, and the operations before it kept their lengths.
        let cut_in: Option<usize> = len_digit
            .and_then(|d| (d as usize).checked_sub(lens.len() - inside.len()))
            .and_then(|k| inside.get(k))
            .map(|(j, _)| *j as usize);
        let covered: BTreeSet<usize> = match (len_digit, cut_in) {
            (None, _) => (0..ops.len()).collect(),
            (Some(_), Some(j)) => (0..j).collect(),
            (Some(d), None) => {
                let upto = len_after.iter().rposition(|a| *a == d).map_or(0, |p| p + 1);
                (0..upto).collect()
            }
        };
        let chosen_len = len_digit.and_then(|d| lens.get(d as usize).copied());
        // What a failed sync dropped is one line, whatever number of blocks.
        let dropped = pending.dropped.get(file).copied().unwrap_or(0);
        let mut dropped_fate: Option<(usize, bool)> = None;
        for (j, (event, _)) in ops.iter().enumerate() {
            let (all, kept) = touched.get(&(j as u32)).copied().unwrap_or((0, 0));
            // Stale bytes show only where the file grew, which the length
            // it kept decides; the line says what the state allows.
            let instead = if stale && matches!(ops.get(j), Some((_, FileOp::Write { .. }))) {
                "; where the file grew, stale bytes are there instead"
            } else {
                ""
            };
            let fate = if let (true, Some(len)) = (cut_in == Some(j), chosen_len) {
                if kept < all && kept == 0 {
                    format!(
                        "its bytes did not reach the disk, and the file ends at {len}, inside \
                         this write{instead}"
                    )
                } else if kept < all {
                    format!(
                        "torn: {kept} of its {all} blocks reached the disk, and the file ends \
                         at {len}, inside this write{instead}"
                    )
                } else {
                    format!("the file ends at {len}, part-way through this write")
                }
            } else if kept < all && kept == 0 {
                format!("its bytes did not reach the disk{instead}")
            } else if kept < all {
                format!("torn: {kept} of its {all} blocks reached the disk{instead}")
            } else if !covered.contains(&j) {
                match chosen_len {
                    Some(len) => format!("the file's length stayed {len}"),
                    None => "the file's length did not change".to_owned(),
                }
            } else {
                "kept".to_owned()
            };
            if j < dropped {
                let lost = dropped_fate.is_some_and(|(_, lost)| lost) || fate != "kept";
                dropped_fate = Some((*event, lost));
            } else {
                let _ = out.insert(*event, fate);
            }
        }
        if let Some((event, lost)) = dropped_fate {
            let fate = if lost {
                "the sync failed, and not all of what it was to write reached the disk"
            } else {
                "kept"
            };
            let _ = out.insert(event, fate.to_owned());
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

/// Runs `workload` once in the real directory `dir`, then `check` once on
/// what it left. No crash, no simulated disk, nothing recorded.
///
/// This answers one question: do the workload and the check agree when
/// nothing goes wrong? It is for the places where the crash states cannot
/// be built: a test for the kernel backend on a machine without
/// `dm-log-writes`, or on macOS or Windows. The same two closures go to
/// [`Outage::run`] where they can.
///
/// `dir` is created if it is missing and is left as the workload and the
/// check leave it. Returns how many acknowledgements the workload pushed.
///
/// ```
/// # fn main() -> Result<(), outage::Error> {
/// let dir = std::env::temp_dir().join(format!("outage-doc-{}", std::process::id()));
/// let pushed = outage::dry_run(
///     &dir,
///     |dir, acks| {
///         std::fs::write(dir.join("value"), b"42")?;
///         acks.push("value is 42");
///         std::io::Result::Ok(())
///     },
///     |dir, _acked: &[&str]| match std::fs::read(dir.join("value")) {
///         Ok(bytes) if bytes == b"42" => Ok(()),
///         other => Err(format!("value is {other:?}")),
///     },
/// )?;
/// assert_eq!(pushed, 1);
/// # let _ = std::fs::remove_dir_all(&dir);
/// # Ok(())
/// # }
/// ```
///
/// # Errors
///
/// [`Error::Workload`] when the workload fails, [`Error::NoAcknowledgement`]
/// when it pushed nothing, [`Error::CheckFailsWithoutCrash`] when the check
/// rejects what the workload left, and [`Error::Io`] when `dir` cannot be
/// created. Never [`Error::Failed`]: no crash state is built.
pub fn dry_run<A, W, C, EW, EC>(
    dir: impl AsRef<Path>,
    workload: W,
    check: C,
) -> Result<usize, Error>
where
    W: FnOnce(&Path, &mut Acks<A>) -> Result<(), EW>,
    C: Fn(&Path, &[A]) -> Result<(), EC>,
    EW: fmt::Display,
    EC: fmt::Display,
{
    let dir = dir.as_ref();
    std::fs::create_dir_all(dir)?;
    let mut acks = Acks::new(Marker::None);
    workload(dir, &mut acks).map_err(|e| Error::Workload(e.to_string()))?;
    let acks = acks.finish()?;
    if acks.is_empty() {
        return Err(Error::NoAcknowledgement);
    }
    guarded(dir, &acks, &check).map_err(Error::CheckFailsWithoutCrash)?;
    Ok(acks.len())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cuts(left: usize, states: usize) -> Cuts {
        Cuts {
            budget: Budget::new(4, left),
            left,
            planned_left: states as u128,
            tried: 0,
            fresh: 0,
            rng: Rng::new(1),
            seen: HashSet::new(),
        }
    }

    /// The share of the next planned state, which is new.
    fn next_share(cuts: &mut Cuts) -> usize {
        cuts.tried();
        cuts.share(usize::MAX)
    }

    #[test]
    fn test_shares_go_to_new_states_when_most_planned_states_are_duplicates() {
        // 1,440 planned states, one in eighty of them new.
        let mut cuts = cuts(120, 1_440);
        let mut shares = Vec::new();
        for planned in 0..1_440 {
            cuts.tried();
            if planned % 80 == 0 {
                let share = cuts.share(usize::MAX);
                cuts.left -= share;
                shares.push(share);
            }
        }
        assert_eq!(shares.len(), 18);
        // With an even split over every planned state, one new state in
        // twelve would get a single check. Here most of the budget is used
        // and the later states are not left with nothing.
        assert!(shares.iter().sum::<usize>() >= 100, "{shares:?}");
        assert!(shares[6..].iter().all(|s| *s >= 2), "{shares:?}");
    }

    #[test]
    fn test_a_share_is_within_what_the_workload_budget_still_allows() {
        // Two checks left in the workload's budget: half of what is left
        // each, however many states were planned.
        let mut cuts = cuts(100, 1_000_000);
        cuts.tried();
        assert_eq!(cuts.share(2), 50);
    }

    #[test]
    fn test_shares_add_up_to_the_budget_in_even_parts() {
        let mut cuts = cuts(1_000, 300);
        let shares: Vec<usize> = (0..300)
            .map(|_| {
                let share = next_share(&mut cuts);
                cuts.left -= share;
                share
            })
            .collect();
        assert_eq!(shares.iter().sum::<usize>(), 1_000);
        assert!(shares.iter().all(|s| (2..=5).contains(s)), "{shares:?}");
    }

    #[test]
    fn test_a_budget_smaller_than_the_run_is_not_spent_on_its_first_states() {
        let mut cuts = cuts(10, 200);
        let shares: Vec<usize> = (0..200)
            .map(|_| {
                let share = next_share(&mut cuts);
                cuts.left -= share;
                share
            })
            .collect();
        assert_eq!(shares.iter().sum::<usize>(), 10);
        assert!(shares.iter().all(|s| *s <= 1));
        assert!(shares[100..].iter().sum::<usize>() >= 2, "{shares:?}");
    }

    #[test]
    fn test_an_unspent_share_goes_back_to_the_states_that_follow() {
        let mut spread = cuts(100, 10);
        // Nine states spend nothing; the last may spend all of it.
        for _ in 0..9 {
            let _ = next_share(&mut spread);
        }
        assert_eq!(next_share(&mut spread), 100);
        assert_eq!(next_share(&mut cuts(usize::MAX, 0)), usize::MAX);
    }

    #[test]
    fn test_second_seed_depends_on_every_part() {
        let base = second_seed(1, 2, 3, 4);
        assert_eq!(base, second_seed(1, 2, 3, 4));
        for other in [
            second_seed(9, 2, 3, 4),
            second_seed(1, 9, 3, 4),
            second_seed(1, 2, 9, 4),
            second_seed(1, 2, 3, 9),
        ] {
            assert_ne!(base, other);
        }
    }
}
