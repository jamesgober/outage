//! Rebuilds the device as a crash would have left it, from a
//! `dm-log-writes` log, and checks each state.

use std::{
    collections::BTreeSet,
    fs::{File, OpenOptions},
    io,
    path::{Path, PathBuf},
};

use super::log::{Entry, Log};
use crate::{
    rng::Rng,
    run::{Budget, Error, Failure, RecoveryCrash, Report},
};

/// The mark the kernel backend logs when it makes the device fail.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub(crate) const FAULT: &str = "outage-fault";
/// The mark logged just before the check starts on a logged crash state.
pub(crate) const CHECK: &str = "outage-check";
/// The mark logged when that check has returned and its writes are flushed.
pub(crate) const CHECKED: &str = "outage-checked";

/// Which members of a run of `k` cached writes a crash before their flush
/// could have kept, besides none and all (the prefix states cover those):
/// at most `cap` distinct subsets, each sorted. Every proper subset when
/// they fit; otherwise each write alone and all but each one (as many as
/// fit), then seeded random subsets. Some of them keep the run's first
/// writes and no others; [`plan`] leaves those out, since the prefix
/// states cover them too.
#[must_use]
pub(crate) fn subsets(k: usize, cap: usize, seed: u64) -> Vec<Vec<usize>> {
    let mut out: Vec<Vec<usize>> = Vec::new();
    if k < 2 || cap == 0 {
        return out;
    }
    if k < 63 && (1u64 << k) - 2 <= cap as u64 {
        for mask in 1..(1u64 << k) - 1 {
            out.push((0..k).filter(|i| mask & (1 << i) != 0).collect());
        }
        return out;
    }
    let mut seen = BTreeSet::new();
    let mut add = |s: Vec<usize>, out: &mut Vec<Vec<usize>>| {
        if out.len() < cap && !s.is_empty() && s.len() < k && seen.insert(s.clone()) {
            out.push(s);
        }
    };
    for i in 0..k {
        if out.len() >= cap {
            // Each further "all but one" would be built and thrown away.
            break;
        }
        add(vec![i], &mut out);
        add((0..k).filter(|j| *j != i).collect(), &mut out);
    }
    let mut rng = Rng::new(seed);
    // Bounded: duplicates are skipped, never retried for ever.
    for _ in 0..cap.saturating_mul(8) {
        if out.len() == cap {
            break;
        }
        let s: Vec<usize> = (0..k).filter(|_| rng.next() >> 63 == 1).collect();
        add(s, &mut out);
    }
    out
}

/// One crash state of a logged device: the entries that reached it whole,
/// and what else did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Cut {
    /// Every entry up to and including this one.
    After(usize),
    /// Every entry before `start`, then only `kept` (positions in the run)
    /// of the run of `len` cached writes that starts there.
    Subset {
        start: usize,
        len: usize,
        kept: Vec<usize>,
    },
    /// Every entry before `entry`, then the first `bytes` of it.
    Torn { entry: usize, bytes: u64 },
}

impl Cut {
    /// How many entries, from the first, reached the device whole.
    pub(crate) fn whole(&self) -> usize {
        match self {
            Cut::After(n) => n + 1,
            Cut::Subset { start, .. } => *start,
            Cut::Torn { entry, .. } => *entry,
        }
    }

    /// The entry a report names as the crash point.
    pub(crate) fn point(&self) -> usize {
        match self {
            Cut::After(n) => *n,
            Cut::Subset { start, len, .. } => (start + len).saturating_sub(1),
            Cut::Torn { entry, .. } => *entry,
        }
    }

    /// What the crash took, for a report. Entries are numbered from
    /// `origin`.
    fn lost(&self, entries: &[Entry], origin: usize) -> Vec<String> {
        match self {
            Cut::After(_) => Vec::new(),
            Cut::Subset { start, len, kept } => vec![format!(
                "of the {len} writes cached before entry {}, only {kept:?} reached the device \
                 (the run starts at entry {})",
                start + len - origin,
                start - origin
            )],
            Cut::Torn { entry, bytes } => vec![format!(
                "entry {} was torn: its first {bytes} of {} bytes reached the device, nothing \
                 after it",
                entry - origin,
                entries.get(*entry).map_or(0, Entry::len)
            )],
        }
    }
}

/// Where a write can be cut: up to `most` of the boundaries of `block`
/// bytes that lie strictly inside it (the first, the middle one and the
/// last), as lengths from the write's start.
fn tears(entry: &Entry, block: u64, most: usize) -> Vec<u64> {
    if most == 0 || !entry.is_write() {
        return Vec::new();
    }
    let block = block.max(1);
    let (at, len) = (entry.offset(), entry.len());
    let Some(end) = at.checked_add(len) else {
        return Vec::new();
    };
    let Some(first) = (at / block + 1).checked_mul(block) else {
        return Vec::new();
    };
    if first >= end {
        return Vec::new();
    }
    let count = (end - 1 - first) / block + 1;
    let mut picks = vec![0, count / 2, count - 1];
    picks.dedup();
    picks
        .into_iter()
        .take(most)
        .map(|i| first + i * block - at)
        .collect()
}

/// Whether `kept` (sorted positions in a run of cached writes) is the
/// run's first writes and no others.
fn is_prefix(kept: &[usize]) -> bool {
    kept.iter().enumerate().all(|(i, position)| i == *position)
}

/// The crash states of entries `first..end`, in the order they are built:
/// at each entry, the subsets of the run of cached writes that starts
/// there, then the entry torn, then the device with the entry applied. A
/// subset that keeps the run's first writes and no others is left out: it
/// is the device with the last of them applied.
pub(crate) fn plan(
    entries: &[Entry],
    first: usize,
    end: usize,
    block: u64,
    subset_cap: usize,
    tear_cap: usize,
    seed: u64,
) -> Vec<Cut> {
    let end = end.min(entries.len());
    let mut cuts = Vec::new();
    let mut run_end = first;
    for n in first..end {
        let Some(entry) = entries.get(n) else { break };
        if n >= run_end && entry.is_cached_write() {
            let len = entries[n..end]
                .iter()
                .take_while(|e| e.is_cached_write())
                .count();
            run_end = n + len;
            for kept in subsets(len, subset_cap, seed ^ n as u64) {
                // The first writes of the run and no others: that is the
                // device after the last of them, which is a state of its
                // own further down.
                if is_prefix(&kept) {
                    continue;
                }
                cuts.push(Cut::Subset {
                    start: n,
                    len,
                    kept,
                });
            }
        }
        for bytes in tears(entry, block, tear_cap) {
            cuts.push(Cut::Torn { entry: n, bytes });
        }
        cuts.push(Cut::After(n));
    }
    cuts
}

/// At most `most` of `cuts`, in their order: all of them when they fit, a
/// seeded sample otherwise.
fn sample(cuts: Vec<Cut>, most: usize, rng: &mut Rng) -> Vec<Cut> {
    if cuts.len() <= most {
        return cuts;
    }
    let mut order: Vec<usize> = (0..cuts.len()).collect();
    for i in 0..most {
        let j = i + rng.below((order.len() - i) as u64) as usize;
        order.swap(i, j);
    }
    let keep: BTreeSet<usize> = order.into_iter().take(most).collect();
    cuts.into_iter()
        .enumerate()
        .filter_map(|(i, cut)| keep.contains(&i).then_some(cut))
        .collect()
}

/// Where each acknowledgement's mark (`a0`, `a1`, ...) sits in the log.
fn ack_marks(entries: &[Entry], acks: usize) -> Result<Vec<usize>, Error> {
    let mut at = Vec::with_capacity(acks);
    for (n, entry) in entries.iter().enumerate() {
        let Some(number) = entry
            .mark()
            .and_then(|m| m.strip_prefix('a')?.parse::<usize>().ok())
        else {
            continue;
        };
        if number != at.len() || number >= acks {
            return Err(Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "outage: the log's mark a{number} is out of order: {} of {acks} \
                     acknowledgements were marked before it",
                    at.len()
                ),
            )));
        }
        at.push(n);
    }
    if at.len() != acks {
        return Err(Error::Io(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "outage: the log holds the marks of {} of {acks} acknowledgements",
                at.len()
            ),
        )));
    }
    Ok(at)
}

fn mark_at(entries: &[Entry], label: &str) -> Result<usize, Error> {
    entries
        .iter()
        .position(|e| e.mark() == Some(label))
        .ok_or_else(|| {
            Error::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("outage: the log has no mark `{label}`"),
            ))
        })
}

/// The entries `first..=last` as report lines, numbered from `origin`.
fn trace(entries: &[Entry], origin: usize, last: usize) -> Vec<String> {
    let first = last.saturating_sub(39).max(origin);
    let mut lines = Vec::new();
    if first > origin {
        lines.push(format!("... {} earlier log entries", first - origin));
    }
    for (i, e) in entries.iter().enumerate().take(last + 1).skip(first) {
        lines.push(format!("{:>5}  {}", i - origin, e.describe()));
    }
    lines
}

/// The images of one walk through a log: a base the entries are applied to
/// in order, and the copy of it each state is built in.
struct Images<'a> {
    log: &'a Log,
    base: File,
    base_path: PathBuf,
    state_path: PathBuf,
    whole: usize,
    made_base: bool,
    /// The size of the device: no entry may reach past it.
    size: u64,
    /// A state failed its check: its image stays for whoever reads the
    /// failure.
    keep: bool,
}

impl Drop for Images<'_> {
    /// However the walk ends, an error in the middle included, the images
    /// it made do not stay: each is the size of the device. The one
    /// exception is the image of a state that failed its check, which the
    /// failure names. The base it was built from goes like the rest.
    fn drop(&mut self) {
        if !self.keep {
            let _ = std::fs::remove_file(&self.state_path);
        }
        if self.made_base {
            let _ = std::fs::remove_file(&self.base_path);
        }
    }
}

/// A log entry that does not fit the device it is replayed onto. Applying
/// it would grow the image, by as much as a damaged log says.
fn fits(entry: &Entry, n: usize, size: u64) -> io::Result<()> {
    match entry.offset().checked_add(entry.len()) {
        Some(end) if end <= size => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidData,
            format!(
                "outage: dm-log-writes log: entry {n} ({}) reaches past the end of the \
                 {size}-byte device",
                entry.describe()
            ),
        )),
    }
}

impl<'a> Images<'a> {
    /// Starts from an empty device of `size` bytes.
    fn fresh(log: &'a Log, base_path: PathBuf, state_path: PathBuf, size: u64) -> io::Result<Self> {
        let base = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&base_path)
            .map_err(|e| {
                io::Error::new(
                    e.kind(),
                    format!(
                        "outage: the work directory cannot hold {}: {e}",
                        base_path.display()
                    ),
                )
            })?;
        base.set_len(size)?;
        Ok(Self {
            log,
            base,
            base_path,
            state_path,
            whole: 0,
            made_base: true,
            size,
            keep: false,
        })
    }

    /// Starts from the image at `base_path`, which the walk changes.
    fn onto(log: &'a Log, base_path: PathBuf, state_path: PathBuf) -> io::Result<Self> {
        let base = OpenOptions::new().read(true).write(true).open(&base_path)?;
        let size = base.metadata()?.len();
        Ok(Self {
            log,
            base,
            base_path,
            state_path,
            whole: 0,
            made_base: false,
            size,
            keep: false,
        })
    }

    /// Builds the state of `cut` at the state path. Cuts must come in the
    /// order [`plan`] gives them.
    fn build(&mut self, cut: &Cut) -> io::Result<()> {
        let entries = self.log.entries();
        while self.whole < cut.whole() {
            let Some(entry) = entries.get(self.whole) else {
                break;
            };
            fits(entry, self.whole, self.size)?;
            self.log.apply(&self.base, entry)?;
            self.whole += 1;
        }
        copy_image(&self.base_path, &self.state_path)?;
        let parts: Vec<(usize, Option<u64>)> = match cut {
            Cut::After(_) => Vec::new(),
            Cut::Subset { start, kept, .. } => kept.iter().map(|i| (start + i, None)).collect(),
            Cut::Torn { entry, bytes } => vec![(*entry, Some(*bytes))],
        };
        if parts.is_empty() {
            return Ok(());
        }
        let image = OpenOptions::new().write(true).open(&self.state_path)?;
        for (n, bytes) in parts {
            if let Some(entry) = entries.get(n) {
                fits(entry, n, self.size)?;
                self.log
                    .apply_part(&image, entry, bytes.unwrap_or(entry.len()))?;
            }
        }
        Ok(())
    }

    /// The state passed: its image is removed.
    fn passed(&self) -> io::Result<()> {
        std::fs::remove_file(&self.state_path)
    }

    fn finish(mut self) -> io::Result<()> {
        if self.made_base {
            self.made_base = false;
            std::fs::remove_file(&self.base_path)?;
        }
        Ok(())
    }
}

/// How a replay explores a log.
///
/// # Examples
///
/// ```
/// # // A log image: the super block, then a header sector for each entry
/// # // (sector, sectors, flags, label) and, for a write, its data.
/// # // Flags: FLUSH 1, FUA 2, DISCARD 4, MARK 8.
/// # fn log_image(entries: &[(u64, u64, u64, &str)]) -> Vec<u8> {
/// #     let count = entries.len() as u64;
/// #     let mut image = [0x006a_7366_7773_6872, 1, count].map(u64::to_le_bytes).concat();
/// #     image.extend(512u32.to_le_bytes());
/// #     image.resize(512, 0);
/// #     for &(sector, sectors, flags, label) in entries {
/// #         let end = image.len() + 512;
/// #         let header = [sector, sectors, flags, label.len() as u64].map(u64::to_le_bytes);
/// #         image.extend(header.concat());
/// #         image.extend(label.bytes());
/// #         image.resize(end, 0);
/// #         if flags & 4 == 0 {
/// #             image.resize(end + sectors as usize * 512, 0xAB);
/// #         }
/// #     }
/// #     image
/// # }
/// # let dir = std::env::temp_dir()
/// #     .join(format!("outage-doc-replayer-{}", std::process::id()));
/// # std::fs::create_dir_all(&dir)?;
/// # let path = dir.join("log");
/// # std::fs::write(&path, log_image(&[(0, 0, 8, "a0"), (3, 1, 0, ""), (0, 0, 1, "")]))?;
/// use outage::kernel::{Log, Replayer};
///
/// // The log holds the mark `a0`, a write of one sector and a flush. The
/// // logged device had eight sectors.
/// let log = Log::open(&path)?;
/// let replayer = Replayer::new(&dir, 8 * 512).subsets(64).tears(0).seed(7);
/// let report = replayer.run(&log, &["first"], |_image, _acked| Ok(()))?;
/// assert_eq!(report.states_checked, 3);
/// # drop(log);
/// # std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct Replayer {
    work: PathBuf,
    size: u64,
    subsets: usize,
    tears: usize,
    block: u64,
    seed: u64,
}

impl Replayer {
    /// A replay onto images of `size` bytes (the size of the logged device),
    /// built in the directory `work`. 16 subsets per run of cached writes,
    /// 3 tears per write at the log's sector size, seed 0.
    ///
    /// # Examples
    ///
    /// ```
    /// # // A log image: the super block, then a header sector for each entry
    /// # // (sector, sectors, flags, label) and, for a write, its data.
    /// # // Flags: FLUSH 1, FUA 2, DISCARD 4, MARK 8.
    /// # fn log_image(entries: &[(u64, u64, u64, &str)]) -> Vec<u8> {
    /// #     let count = entries.len() as u64;
    /// #     let mut image = [0x006a_7366_7773_6872, 1, count].map(u64::to_le_bytes).concat();
    /// #     image.extend(512u32.to_le_bytes());
    /// #     image.resize(512, 0);
    /// #     for &(sector, sectors, flags, label) in entries {
    /// #         let end = image.len() + 512;
    /// #         let header = [sector, sectors, flags, label.len() as u64].map(u64::to_le_bytes);
    /// #         image.extend(header.concat());
    /// #         image.extend(label.bytes());
    /// #         image.resize(end, 0);
    /// #         if flags & 4 == 0 {
    /// #             image.resize(end + sectors as usize * 512, 0xAB);
    /// #         }
    /// #     }
    /// #     image
    /// # }
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-replayer-new-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(0, 0, 8, "a0"), (3, 1, 0, "")]))?;
    /// use outage::kernel::{Log, Replayer};
    ///
    /// // The log holds the mark `a0` and a write of one sector.
    /// let log = Log::open(&path)?;
    /// // The logged device had eight sectors. The images are built in `dir`.
    /// let replayer = Replayer::new(&dir, 8 * 512);
    /// let report = replayer.run(&log, &[()], |_image, _acked| Ok(()))?;
    /// assert_eq!((report.states_checked, report.seed), (2, 0));
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn new(work: impl Into<PathBuf>, size: u64) -> Self {
        Self {
            work: work.into(),
            size,
            subsets: 16,
            tears: 3,
            block: 0,
            seed: 0,
        }
    }

    /// The most subsets looked at for one run of cached writes; `0` checks
    /// prefix states only. A subset that keeps the run's first writes and
    /// no others is the device after the last of them, which is checked
    /// anyway, so it is not checked a second time.
    ///
    /// # Examples
    ///
    /// ```
    /// # // A log image: the super block, then a header sector for each entry
    /// # // (sector, sectors, flags, label) and, for a write, its data.
    /// # // Flags: FLUSH 1, FUA 2, DISCARD 4, MARK 8.
    /// # fn log_image(entries: &[(u64, u64, u64, &str)]) -> Vec<u8> {
    /// #     let count = entries.len() as u64;
    /// #     let mut image = [0x006a_7366_7773_6872, 1, count].map(u64::to_le_bytes).concat();
    /// #     image.extend(512u32.to_le_bytes());
    /// #     image.resize(512, 0);
    /// #     for &(sector, sectors, flags, label) in entries {
    /// #         let end = image.len() + 512;
    /// #         let header = [sector, sectors, flags, label.len() as u64].map(u64::to_le_bytes);
    /// #         image.extend(header.concat());
    /// #         image.extend(label.bytes());
    /// #         image.resize(end, 0);
    /// #         if flags & 4 == 0 {
    /// #             image.resize(end + sectors as usize * 512, 0xAB);
    /// #         }
    /// #     }
    /// #     image
    /// # }
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-replayer-subsets-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # let entries = [(0, 0, 8, "a0"), (0, 1, 0, ""), (1, 1, 0, ""), (2, 1, 0, ""), (0, 0, 1, "")];
    /// # std::fs::write(&path, log_image(&entries))?;
    /// use outage::kernel::{Log, Replayer};
    ///
    /// // The log holds the mark `a0`, three writes of one sector each and the
    /// // flush after them.
    /// let log = Log::open(&path)?;
    /// let replayer = Replayer::new(&dir, 8 * 512);
    /// // Three writes have six proper subsets. Two of them, the first write
    /// // alone and the first two, are the device after one of the writes. That
    /// // leaves four, and the device after each of the five entries.
    /// let report = replayer.run(&log, &[()], |_image, _acked| Ok(()))?;
    /// assert_eq!(report.states_checked, 4 + 5);
    /// let report = replayer.subsets(0).run(&log, &[()], |_image, _acked| Ok(()))?;
    /// assert_eq!(report.states_checked, 5);
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn subsets(mut self, cap: usize) -> Self {
        self.subsets = cap;
        self
    }

    /// For each write, the most states checked in which only its first
    /// blocks reached the device (everything before the write kept, nothing
    /// after it): the first, the middle and the last block boundary inside
    /// it. `0` tears nothing.
    ///
    /// # Examples
    ///
    /// ```
    /// # // A log image: the super block, then a header sector for each entry
    /// # // (sector, sectors, flags, label) and, for a write, its data.
    /// # // Flags: FLUSH 1, FUA 2, DISCARD 4, MARK 8.
    /// # fn log_image(entries: &[(u64, u64, u64, &str)]) -> Vec<u8> {
    /// #     let count = entries.len() as u64;
    /// #     let mut image = [0x006a_7366_7773_6872, 1, count].map(u64::to_le_bytes).concat();
    /// #     image.extend(512u32.to_le_bytes());
    /// #     image.resize(512, 0);
    /// #     for &(sector, sectors, flags, label) in entries {
    /// #         let end = image.len() + 512;
    /// #         let header = [sector, sectors, flags, label.len() as u64].map(u64::to_le_bytes);
    /// #         image.extend(header.concat());
    /// #         image.extend(label.bytes());
    /// #         image.resize(end, 0);
    /// #         if flags & 4 == 0 {
    /// #             image.resize(end + sectors as usize * 512, 0xAB);
    /// #         }
    /// #     }
    /// #     image
    /// # }
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-replayer-tears-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(0, 0, 8, "a0"), (0, 4, 2, "")]))?;
    /// use outage::kernel::{Log, Replayer};
    ///
    /// // The log holds the mark `a0` and a FUA write of four sectors.
    /// let log = Log::open(&path)?;
    /// let replayer = Replayer::new(&dir, 8 * 512);
    /// // The mark, the write cut after one, two and three sectors, the write
    /// // whole.
    /// let report = replayer.run(&log, &[()], |_image, _acked| Ok(()))?;
    /// assert_eq!(report.states_checked, 5);
    /// let report = replayer.tears(0).run(&log, &[()], |_image, _acked| Ok(()))?;
    /// assert_eq!(report.states_checked, 2);
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn tears(mut self, per_write: usize) -> Self {
        self.tears = per_write;
        self
    }

    /// The unit a torn write is cut at, in bytes: the part of a write that
    /// reaches the device whole or not at all. Boundaries are multiples of
    /// it on the device. `0`, the default, is the log's sector size.
    ///
    /// # Examples
    ///
    /// ```
    /// # // A log image: the super block, then a header sector for each entry
    /// # // (sector, sectors, flags, label) and, for a write, its data.
    /// # // Flags: FLUSH 1, FUA 2, DISCARD 4, MARK 8.
    /// # fn log_image(entries: &[(u64, u64, u64, &str)]) -> Vec<u8> {
    /// #     let count = entries.len() as u64;
    /// #     let mut image = [0x006a_7366_7773_6872, 1, count].map(u64::to_le_bytes).concat();
    /// #     image.extend(512u32.to_le_bytes());
    /// #     image.resize(512, 0);
    /// #     for &(sector, sectors, flags, label) in entries {
    /// #         let end = image.len() + 512;
    /// #         let header = [sector, sectors, flags, label.len() as u64].map(u64::to_le_bytes);
    /// #         image.extend(header.concat());
    /// #         image.extend(label.bytes());
    /// #         image.resize(end, 0);
    /// #         if flags & 4 == 0 {
    /// #             image.resize(end + sectors as usize * 512, 0xAB);
    /// #         }
    /// #     }
    /// #     image
    /// # }
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-replayer-block-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(0, 0, 8, "a0"), (0, 4, 2, "")]))?;
    /// use outage::kernel::{Log, Replayer};
    ///
    /// // The log holds the mark `a0` and a FUA write of four 512-byte sectors.
    /// let log = Log::open(&path)?;
    /// let replayer = Replayer::new(&dir, 8 * 512).block(1024);
    /// // The mark, the write cut after its first 1024 bytes, the write whole.
    /// let report = replayer.run(&log, &[()], |_image, _acked| Ok(()))?;
    /// assert_eq!(report.states_checked, 3);
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn block(mut self, bytes: u64) -> Self {
        self.block = bytes;
        self
    }

    /// Mixed into the seed of each run's random subsets. With `0` the
    /// subsets are those of a run's first entry index alone.
    ///
    /// # Examples
    ///
    /// ```
    /// # // A log image: the super block, then a header sector for each entry
    /// # // (sector, sectors, flags, label) and, for a write, its data.
    /// # // Flags: FLUSH 1, FUA 2, DISCARD 4, MARK 8.
    /// # fn log_image(entries: &[(u64, u64, u64, &str)]) -> Vec<u8> {
    /// #     let count = entries.len() as u64;
    /// #     let mut image = [0x006a_7366_7773_6872, 1, count].map(u64::to_le_bytes).concat();
    /// #     image.extend(512u32.to_le_bytes());
    /// #     image.resize(512, 0);
    /// #     for &(sector, sectors, flags, label) in entries {
    /// #         let end = image.len() + 512;
    /// #         let header = [sector, sectors, flags, label.len() as u64].map(u64::to_le_bytes);
    /// #         image.extend(header.concat());
    /// #         image.extend(label.bytes());
    /// #         image.resize(end, 0);
    /// #         if flags & 4 == 0 {
    /// #             image.resize(end + sectors as usize * 512, 0xAB);
    /// #         }
    /// #     }
    /// #     image
    /// # }
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-replayer-seed-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(0, 0, 8, "a0"), (3, 1, 0, "")]))?;
    /// use outage::kernel::{Log, Replayer};
    ///
    /// // The log holds the mark `a0` and a write of one sector.
    /// let log = Log::open(&path)?;
    /// let replayer = Replayer::new(&dir, 8 * 512).seed(7);
    /// let report = replayer.run(&log, &[()], |_image, _acked| Ok(()))?;
    /// assert_eq!(report.seed, 7);
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    #[must_use]
    pub fn seed(mut self, seed: u64) -> Self {
        self.seed = seed;
        self
    }

    /// Replays `log` and calls `check_image` on a copy of the device for
    /// each crash state, with the acknowledgements whose marks precede it.
    ///
    /// Acknowledgement `n` is the mark `a<n>` in the log; other marks are
    /// ignored. States start at the first acknowledgement's mark:
    ///
    /// - after **every** entry from there on, the device as the log has it
    ///   up to and including that entry;
    /// - for each run of cached writes, the device with only some of them
    ///   applied (in log order): every proper subset when they fit the cap
    ///   set with [`subsets`](Self::subsets), otherwise each write alone,
    ///   all but each one, then seeded random subsets. The ones that keep
    ///   the first writes and no others are left out: each is the device
    ///   after one of those writes, which the line above has;
    /// - each write cut short ([`tears`](Self::tears)).
    ///
    /// `check_image` gets the path of the image file; mounting it is the
    /// caller's part (the kernel backend does it with `mount -o loop`). An
    /// image that passes is removed; the failing one is kept and named in
    /// the [`Failure`].
    ///
    /// # Examples
    ///
    /// ```
    /// # // A log image: the super block, then a header sector for each entry
    /// # // (sector, sectors, flags, label) and, for a write, its data.
    /// # // Flags: FLUSH 1, FUA 2, DISCARD 4, MARK 8.
    /// # fn log_image(entries: &[(u64, u64, u64, &str)]) -> Vec<u8> {
    /// #     let count = entries.len() as u64;
    /// #     let mut image = [0x006a_7366_7773_6872, 1, count].map(u64::to_le_bytes).concat();
    /// #     image.extend(512u32.to_le_bytes());
    /// #     image.resize(512, 0);
    /// #     for &(sector, sectors, flags, label) in entries {
    /// #         let end = image.len() + 512;
    /// #         let header = [sector, sectors, flags, label.len() as u64].map(u64::to_le_bytes);
    /// #         image.extend(header.concat());
    /// #         image.extend(label.bytes());
    /// #         image.resize(end, 0);
    /// #         if flags & 4 == 0 {
    /// #             image.resize(end + sectors as usize * 512, 0xAB);
    /// #         }
    /// #     }
    /// #     image
    /// # }
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-replayer-run-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(0, 0, 8, "a0"), (3, 1, 0, ""), (0, 0, 1, "")]))?;
    /// use outage::kernel::{Log, Replayer};
    ///
    /// // The log holds the mark `a0`, a cached write of one sector and a flush.
    /// // The logged device had eight sectors.
    /// let log = Log::open(&path)?;
    /// let mut states = 0;
    /// let report = Replayer::new(&dir, 8 * 512).run(&log, &["first"], |image, acked| {
    ///     states += 1;
    ///     // A check of a real store mounts the image, or reads it as here.
    ///     let device = std::fs::read(image).map_err(|e| e.to_string())?;
    ///     if device.len() == 8 * 512 && acked == ["first"] {
    ///         Ok(())
    ///     } else {
    ///         Err(format!("{} bytes, acknowledged {acked:?}", device.len()))
    ///     }
    /// })?;
    /// // The device after the mark, after the write and after the flush.
    /// assert_eq!((states, report.states_checked), (3, 3));
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), Box<dyn std::error::Error>>(())
    /// ```
    ///
    /// # Errors
    ///
    /// [`Error::Failed`] for the first state `check_image` rejects;
    /// [`Error::Io`] if an image cannot be built or the log's marks do not
    /// match `acks` (missing, or out of order).
    pub fn run<A>(
        &self,
        log: &Log,
        acks: &[A],
        mut check_image: impl FnMut(&Path, &[A]) -> Result<(), String>,
    ) -> Result<Report, Error> {
        Explore {
            replayer: self,
            log,
            acks,
            from: None,
            note: None,
            second: None,
            stuck: &|| false,
        }
        .run(&mut check_image, &mut |_, _| {
            Err(io::Error::other("outage: this replay logs no recovery"))
        })
    }

    fn block_of(&self, log: &Log) -> u64 {
        if self.block == 0 {
            log.sector_size()
        } else {
            self.block
        }
    }
}

/// One exploration of a log, as the kernel backend runs it.
pub(crate) struct Explore<'a, A> {
    pub(crate) replayer: &'a Replayer,
    pub(crate) log: &'a Log,
    pub(crate) acks: &'a [A],
    /// Start at this mark instead of the first acknowledgement's.
    pub(crate) from: Option<&'a str>,
    /// Added to the rules a failure prints.
    pub(crate) note: Option<String>,
    /// The budget of second crashes, during recovery; `None` runs the check
    /// once per state.
    pub(crate) second: Option<Budget>,
    /// Whether the check that just returned left its state mounted. Its
    /// message is then no verdict, and its image is not to be built again
    /// or kept: the walk stops with an error.
    pub(crate) stuck: &'a dyn Fn() -> bool,
}

/// The error of a walk that stops because a state would not unmount.
fn still_mounted() -> Error {
    Error::Io(io::Error::other("outage: could not unmount the state"))
}

/// A function that runs the check on a device image.
pub(crate) type CheckImage<'f, A> = dyn FnMut(&Path, &[A]) -> Result<(), String> + 'f;
/// A function that runs the check on a copy of a device image with the
/// device's writes logged, between the marks [`CHECK`] and [`CHECKED`], and
/// returns the log's path; or the check's message when it rejects the
/// state. It must leave the image itself as it was.
pub(crate) type Recover<'f, A> = dyn FnMut(&Path, &[A]) -> io::Result<Result<PathBuf, String>> + 'f;

impl<A> Explore<'_, A> {
    pub(crate) fn run(
        self,
        check_image: &mut CheckImage<'_, A>,
        recover: &mut Recover<'_, A>,
    ) -> Result<Report, Error> {
        let replayer = self.replayer;
        let entries = self.log.entries();
        let mut report = Report {
            operations: entries.len(),
            acknowledgements: self.acks.len(),
            crash_points: 0,
            crash_points_skipped: 0,
            states_checked: 0,
            duplicates_skipped: 0,
            exhaustive: false,
            seed: replayer.seed,
            recovery_crash_points: 0,
            recovery_states_checked: 0,
            recovery_exhaustive: false,
        };
        let marks = ack_marks(entries, self.acks.len())?;
        let first = match self.from {
            Some(label) => mark_at(entries, label)?,
            None => match marks.first() {
                Some(first) => *first,
                None => return Ok(report),
            },
        };
        let block = replayer.block_of(self.log);
        let mut cuts = vec![Cut::After(first)];
        cuts.extend(plan(
            entries,
            first + 1,
            entries.len(),
            block,
            replayer.subsets,
            replayer.tears,
            replayer.seed,
        ));
        let state_path = replayer.work.join("outage-state.img");
        let mut images = Images::fresh(
            self.log,
            replayer.work.join("outage-base.img"),
            state_path.clone(),
            replayer.size,
        )?;
        let mut left = self.second.map_or(0, |b| b.total());
        let mut rng = Rng::new(replayer.seed ^ 0x5EC0_4D5C_4A54_C0DE);
        for (i, cut) in cuts.iter().enumerate() {
            images.build(cut)?;
            let passed = marks.partition_point(|m| *m < cut.whole());
            let acked = self.acks.get(..passed).unwrap_or(self.acks);
            if matches!(cut, Cut::After(_)) {
                report.crash_points += 1;
            }
            report.states_checked += 1;
            let failure = |message: String, kept_at: &Path, recovery: Option<RecoveryCrash>| {
                Error::Failed(Box::new(Failure {
                    message,
                    point: cut.point(),
                    operations: entries.len(),
                    at: entries
                        .get(cut.point())
                        .map(Entry::describe)
                        .unwrap_or_default(),
                    acknowledged: passed,
                    lost: cut.lost(entries, 0),
                    trace: trace(entries, 0, cut.point()),
                    replay: None,
                    seed: replayer.seed,
                    rules: self.rules(block),
                    image: None,
                    kept_at: Some(kept_at.to_path_buf()),
                    recovery,
                }))
            };
            // An equal share of the second crashes that are left for each
            // state still to come; a remainder goes to states the seed
            // picks. A state with no share is checked without logging.
            let ahead = cuts.len() - i;
            let mut share = left / ahead;
            if rng.below(ahead as u64) < (left % ahead) as u64 {
                share += 1;
            }
            match self.second {
                Some(budget) if share > 0 => {
                    let recovery_log = match recover(&state_path, acked)? {
                        Ok(path) => path,
                        Err(message) => {
                            images.keep = true;
                            return Err(failure(message, &state_path, None));
                        }
                    };
                    let second = Second {
                        replayer,
                        base: &state_path,
                        acked,
                        share,
                        per_point: budget.per_point(),
                        seed: replayer.seed ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15),
                        stuck: self.stuck,
                    };
                    // A second crash that fails keeps its own image, which
                    // the failure names. The first crash's goes.
                    let used =
                        second.run(&recovery_log, &mut rng, &mut report, check_image, &failure)?;
                    left = left.saturating_sub(used);
                }
                _ => {
                    if let Err(message) = check_image(&state_path, acked) {
                        if (self.stuck)() {
                            return Err(still_mounted());
                        }
                        // The check mounted the image: the file system
                        // replayed its journal into it, and the check may
                        // have written. What is kept is the state as the
                        // crash left it, so it is built again.
                        images.build(cut)?;
                        images.keep = true;
                        return Err(failure(message, &state_path, None));
                    }
                }
            }
            images.passed()?;
        }
        images.finish()?;
        Ok(report)
    }

    fn rules(&self, block: u64) -> String {
        let mut rules = "dm-log-writes: the device after each logged entry, subsets of the writes \
                         cached before each flush"
            .to_owned();
        if self.replayer.tears > 0 {
            rules.push_str(&format!(", writes torn at {block}-byte boundaries"));
        }
        if let Some(note) = &self.note {
            rules.push_str("; ");
            rules.push_str(note);
        }
        rules
    }
}

/// The second crashes of one crash state: the states a power cut during
/// the check's own writes could leave.
struct Second<'a, A> {
    replayer: &'a Replayer,
    /// The first crash state's image. The walk applies recovery's entries
    /// to it.
    base: &'a Path,
    acked: &'a [A],
    share: usize,
    per_point: usize,
    seed: u64,
    stuck: &'a dyn Fn() -> bool,
}

impl<A> Second<'_, A> {
    /// Checks up to `share` states. How many it checked.
    fn run(
        &self,
        recovery_log: &Path,
        rng: &mut Rng,
        report: &mut Report,
        check_image: &mut CheckImage<'_, A>,
        failure: &dyn Fn(String, &Path, Option<RecoveryCrash>) -> Error,
    ) -> Result<usize, Error> {
        let log = Log::open(recovery_log)?;
        let entries = log.entries();
        // What the mount itself wrote comes before the first mark and is in
        // every state; what the unmount wrote comes after the second and is
        // in none.
        let origin = mark_at(entries, CHECK)? + 1;
        let end = mark_at(entries, CHECKED)?;
        let all = plan(
            entries,
            origin,
            end,
            self.replayer.block_of(&log),
            self.replayer.subsets.min(self.per_point),
            self.replayer.tears.min(self.per_point),
            self.seed,
        );
        let picked = sample(all, self.share, rng);
        if picked.is_empty() {
            return Ok(0);
        }
        let state_path = self.replayer.work.join("outage-second.img");
        let mut images = Images::onto(&log, self.base.to_path_buf(), state_path.clone())?;
        let mut points = BTreeSet::new();
        for cut in &picked {
            images.build(cut)?;
            let _ = points.insert(cut.point());
            report.recovery_states_checked += 1;
            if let Err(message) = check_image(&state_path, self.acked) {
                if (self.stuck)() {
                    return Err(still_mounted());
                }
                let crash = RecoveryCrash::new(
                    cut.point() - origin,
                    end - origin,
                    entries
                        .get(cut.point())
                        .map(Entry::describe)
                        .unwrap_or_default(),
                    cut.lost(entries, origin),
                    trace(entries, origin, cut.point()),
                );
                // As the second crash left it, not as the check did.
                images.build(cut)?;
                images.keep = true;
                return Err(failure(message, &state_path, Some(crash)));
            }
            images.passed()?;
        }
        images.finish()?;
        report.recovery_crash_points += points.len();
        Ok(picked.len())
    }
}

/// Copies a device image, keeping it sparse where the platform's `cp` can.
pub(crate) fn copy_image(from: &Path, to: &Path) -> io::Result<()> {
    #[cfg(target_os = "linux")]
    {
        let done = std::process::Command::new("cp")
            .arg("--sparse=always")
            // Paths follow: a name that starts with a dash is a name.
            .arg("--")
            .arg(from)
            .arg(to)
            .status()?;
        if done.success() {
            return Ok(());
        }
    }
    std::fs::copy(from, to).map(|_| ())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::kernel::log::testlog::Builder;

    fn temp(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("outage-replay-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn log_of(dir: &Path, b: &Builder) -> Log {
        std::fs::write(dir.join("log"), b.bytes()).unwrap();
        Log::open(dir.join("log")).unwrap()
    }

    /// The reference: store-io's `subsets` (tests/crash.rs),
    /// copied to compare against.
    fn store_io_subsets(k: usize, cap: usize, seed: u64) -> Vec<Vec<usize>> {
        let mut out: Vec<Vec<usize>> = Vec::new();
        if k < 2 || cap == 0 {
            return out;
        }
        if k < 63 && (1u64 << k) - 2 <= cap as u64 {
            for mask in 1..(1u64 << k) - 1 {
                out.push((0..k).filter(|i| mask & (1 << i) != 0).collect());
            }
            return out;
        }
        let mut seen = std::collections::BTreeSet::new();
        let mut add = |s: Vec<usize>, out: &mut Vec<Vec<usize>>| {
            if out.len() < cap && !s.is_empty() && s.len() < k && seen.insert(s.clone()) {
                out.push(s);
            }
        };
        for i in 0..k {
            add(vec![i], &mut out);
            add((0..k).filter(|j| *j != i).collect(), &mut out);
        }
        let mut state = seed;
        let mut next = || {
            state = state.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = state;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        };
        for _ in 0..cap.saturating_mul(8) {
            if out.len() == cap {
                break;
            }
            let s: Vec<usize> = (0..k).filter(|_| next() >> 63 == 1).collect();
            add(s, &mut out);
        }
        out
    }

    #[test]
    fn test_subsets_match_store_io_for_the_same_inputs() {
        for k in [0usize, 1, 2, 3, 6, 7, 10, 40, 200] {
            for cap in [0usize, 1, 16, 64, 126] {
                for seed in [0u64, 1, 99, 12_345] {
                    assert_eq!(
                        subsets(k, cap, seed),
                        store_io_subsets(k, cap, seed),
                        "k {k} cap {cap} seed {seed}"
                    );
                }
            }
        }
    }

    #[test]
    fn test_subsets_are_proper_distinct_and_bounded() {
        assert!(subsets(1, 16, 1).is_empty());
        assert_eq!(subsets(3, 16, 1).len(), 6);
        for (k, cap) in [(5usize, 16usize), (7, 16), (40, 64), (200, 64)] {
            let s = subsets(k, cap, 3);
            assert_eq!(s.len(), cap);
            let distinct: BTreeSet<_> = s.iter().collect();
            assert_eq!(distinct.len(), s.len());
            assert!(s.iter().all(|x| !x.is_empty() && x.len() < k));
            assert!(s.iter().all(|x| x.windows(2).all(|w| w[0] < w[1])));
        }
    }

    /// The image as one byte per sector, for comparing states.
    fn sectors(image: &Path) -> Vec<u8> {
        std::fs::read(image)
            .unwrap()
            .chunks(512)
            .map(|c| c[0])
            .collect()
    }

    #[test]
    fn test_replay_checks_a_prefix_state_after_every_entry_from_the_first_ack() {
        let dir = temp("prefix");
        let mut b = Builder::new(512);
        // Before the first ack: not checked. Then FUA, a mark, a flush.
        let _ = b
            .write(0, 1, 1, true)
            .mark("a0")
            .write(1, 1, 2, true)
            .mark("other")
            .mark("a1")
            .flush();
        let log = log_of(&dir, &b);
        let mut states = Vec::new();
        let report = Replayer::new(&dir, 4 * 512)
            .run(&log, &["first", "second"], |image, acked| {
                states.push((sectors(image), acked.to_vec()));
                Ok(())
            })
            .unwrap();
        assert_eq!((report.crash_points, report.states_checked), (5, 5));
        assert_eq!(states[0], (vec![1, 0, 0, 0], vec!["first"]));
        assert_eq!(states[1], (vec![1, 2, 0, 0], vec!["first"]));
        assert_eq!(states[2].1, vec!["first"]);
        assert_eq!(states[3], (vec![1, 2, 0, 0], vec!["first", "second"]));
        assert_eq!(states.len(), 5);
        assert!(!dir.join("outage-base.img").exists());
        assert!(!dir.join("outage-state.img").exists());
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replay_checks_subsets_of_each_run_of_cached_writes_once() {
        let dir = temp("subsets");
        let mut b = Builder::new(512);
        let _ = b
            .mark("a0")
            .write(0, 1, 1, false)
            .write(1, 1, 2, false)
            .write(2, 1, 3, false)
            .flush();
        let log = log_of(&dir, &b);
        let mut states = Vec::new();
        let report = Replayer::new(&dir, 3 * 512)
            .run(&log, &[()], |image, _| {
                states.push(sectors(image));
                Ok(())
            })
            .unwrap();
        // The mark, then the subsets of the run, then four prefixes. Of the
        // six proper subsets, the first write alone and the first two are
        // two of those prefixes, and are checked there only.
        assert_eq!(report.states_checked, 1 + 4 + 4);
        assert_eq!(report.crash_points, 5);
        let subset_states: BTreeSet<Vec<u8>> = states[1..5].iter().cloned().collect();
        let want: BTreeSet<Vec<u8>> = [vec![0, 2, 0], vec![0, 0, 3], vec![1, 0, 3], vec![0, 2, 3]]
            .into_iter()
            .collect();
        assert_eq!(subset_states, want);
        assert_eq!(
            &states[5..],
            &[vec![1, 0, 0], vec![1, 2, 0], vec![1, 2, 3], vec![1, 2, 3]]
        );
        // No device is checked twice but the one a flush leaves as it was.
        let distinct: BTreeSet<&Vec<u8>> = states.iter().collect();
        assert_eq!(distinct.len(), states.len() - 1);
        // Prefix states only.
        let only = Replayer::new(&dir, 3 * 512)
            .subsets(0)
            .run(&log, &[()], |_, _| Ok(()))
            .unwrap();
        assert_eq!(only.states_checked, 5);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A plan has every subset the cap allows but the ones that keep the
    /// run's first writes and no others, and it has the device after each
    /// of those writes, which is what such a subset would be.
    #[test]
    #[cfg_attr(miri, ignore = "reads its logs from files")]
    fn test_plan_leaves_out_the_subsets_that_are_the_device_after_a_write() {
        assert!(is_prefix(&[0]) && is_prefix(&[0, 1, 2]));
        assert!(!is_prefix(&[1]) && !is_prefix(&[0, 2]));
        let dir = temp("prefix-subsets");
        for k in 2..=7u64 {
            let mut b = Builder::new(512);
            let _ = b.mark("a0");
            for i in 0..k {
                let _ = b.write(i, 1, i as u8 + 1, false);
            }
            let _ = b.flush();
            let log = log_of(&dir, &b);
            let entries = log.entries();
            for cap in [1, 4, 16, 200] {
                let cuts = plan(entries, 1, entries.len(), 512, cap, 0, 9);
                let got: Vec<Vec<usize>> = cuts
                    .iter()
                    .filter_map(|cut| match cut {
                        Cut::Subset { kept, .. } => Some(kept.clone()),
                        _ => None,
                    })
                    .collect();
                let all = subsets(k as usize, cap, 9 ^ 1);
                let want: Vec<Vec<usize>> = all
                    .iter()
                    .filter(|kept| !(0..kept.len()).eq(kept.iter().copied()))
                    .cloned()
                    .collect();
                assert_eq!(got, want, "{k} writes, cap {cap}");
                // What was left out is there as the device after a write.
                for kept in all.iter().filter(|kept| !want.contains(kept)) {
                    assert!(cuts.contains(&Cut::After(kept.len())), "{kept:?}");
                }
                // With every proper subset in reach, the first k - 1 writes
                // give k - 1 of them that are not checked twice.
                if (1usize << k) - 2 <= cap {
                    assert_eq!(all.len() - want.len(), k as usize - 1);
                }
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replay_tears_a_cached_write_at_sector_boundaries() {
        let dir = temp("tears");
        let mut b = Builder::new(512);
        let _ = b.mark("a0").write(0, 4, 7, false).flush();
        let log = log_of(&dir, &b);
        let mut states = Vec::new();
        let _ = Replayer::new(&dir, 4 * 512)
            .tears(8)
            .run(&log, &[()], |image, _| {
                states.push(sectors(image));
                Ok(())
            })
            .unwrap();
        assert!(states.contains(&vec![7, 0, 0, 0]));
        assert!(states.contains(&vec![7, 7, 0, 0]));
        assert!(states.contains(&vec![7, 7, 7, 0]));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replay_reports_the_failing_entry_and_keeps_its_image() {
        let dir = temp("fail");
        let mut b = Builder::new(512);
        let _ = b
            .mark("a0")
            .write(0, 1, 1, false)
            .write(1, 1, 2, false)
            .flush();
        let log = log_of(&dir, &b);
        let result = Replayer::new(&dir, 2 * 512).run(&log, &[()], |image, _| {
            // Sector 1 without sector 0 is the state that fails.
            if sectors(image) == [0, 2] {
                Err("sector 1 without sector 0".to_owned())
            } else {
                Ok(())
            }
        });
        let Err(Error::Failed(failure)) = result else {
            panic!("the subset state should fail");
        };
        assert_eq!(failure.message(), "sector 1 without sector 0");
        assert_eq!(failure.acknowledged(), 1);
        assert!(
            failure.lost()[0].contains("only [1]"),
            "{:?}",
            failure.lost()
        );
        assert!(failure.replay().is_none());
        let kept = failure.kept_at().unwrap();
        assert_eq!(sectors(kept), [0, 2]);
        assert!(failure.to_string().contains("device image"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replay_refuses_a_log_whose_marks_do_not_match_the_acks() {
        let dir = temp("marks");
        let mut b = Builder::new(512);
        let _ = b.mark("a0");
        let log = log_of(&dir, &b);
        let missing = Replayer::new(&dir, 512).run(&log, &[(), ()], |_, _| Ok(()));
        assert!(matches!(missing, Err(Error::Io(_))));
        let mut b = Builder::new(512);
        let _ = b.mark("a1").mark("a0");
        let log = log_of(&dir, &b);
        let disorder = Replayer::new(&dir, 512).run(&log, &[(), ()], |_, _| Ok(()));
        assert!(matches!(disorder, Err(Error::Io(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replay_refuses_an_entry_that_reaches_past_the_device() {
        for discard in [false, true] {
            let dir = temp(if discard {
                "past-discard"
            } else {
                "past-write"
            });
            let mut b = Builder::new(512);
            let _ = b.mark("a0");
            let _ = if discard {
                // A damaged header can claim any length: no data follows a
                // discard, so only the device's size can refuse it.
                b.discard(2, u64::MAX / 1024)
            } else {
                b.write(3, 2, 7, true)
            };
            let log = log_of(&dir, &b);
            let result = Replayer::new(&dir, 4 * 512).run(&log, &[()], |_, _| Ok(()));
            match result {
                Err(Error::Io(e)) => {
                    assert_eq!(e.kind(), io::ErrorKind::InvalidData);
                    assert!(e.to_string().contains("reaches past the end"), "{e}");
                }
                other => panic!("expected a refused entry, got {other:?}"),
            }
            // A replay that stops with an error leaves no image behind.
            for image in ["outage-base.img", "outage-state.img"] {
                assert!(!dir.join(image).exists(), "{image} was left");
            }
            let _ = std::fs::remove_dir_all(&dir);
        }
    }

    #[test]
    fn test_replay_names_a_work_directory_it_cannot_use() {
        let dir = temp("no-work");
        let mut b = Builder::new(512);
        let _ = b.mark("a0");
        let _ = b.write(1, 1, 7, true);
        let log = log_of(&dir, &b);
        let missing = dir.join("not-there");
        let result = Replayer::new(&missing, 4 * 512).run(&log, &[()], |_, _| Ok(()));
        let Err(Error::Io(e)) = result else {
            panic!("expected an error, got {result:?}");
        };
        assert!(e.to_string().contains("not-there"), "{e}");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replay_tears_a_fua_write_too_and_only_at_block_boundaries() {
        let dir = temp("fua");
        let mut b = Builder::new(512);
        let _ = b.mark("a0").write(0, 4, 7, true);
        let log = log_of(&dir, &b);
        let mut states = Vec::new();
        let report = Replayer::new(&dir, 4 * 512)
            .run(&log, &[()], |image, _| {
                states.push(sectors(image));
                Ok(())
            })
            .unwrap();
        // The mark, three tears, the whole write.
        assert_eq!((report.states_checked, report.crash_points), (5, 2));
        assert_eq!(
            &states[1..4],
            &[vec![7, 0, 0, 0], vec![7, 7, 0, 0], vec![7, 7, 7, 0]]
        );
        // 1024-byte blocks: one boundary inside the write.
        let mut states = Vec::new();
        let _ = Replayer::new(&dir, 4 * 512)
            .block(1024)
            .run(&log, &[()], |image, _| {
                states.push(sectors(image));
                Ok(())
            })
            .unwrap();
        assert_eq!(
            states,
            [vec![0, 0, 0, 0], vec![7, 7, 0, 0], vec![7, 7, 7, 7]]
        );
        // Off.
        let none = Replayer::new(&dir, 4 * 512)
            .tears(0)
            .run(&log, &[()], |_, _| Ok(()))
            .unwrap();
        assert_eq!(none.states_checked, 2);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_tears_are_cut_at_device_offsets_that_are_multiples_of_the_block() {
        let dir = temp("offsets");
        let mut b = Builder::new(512);
        // Sectors 1, 2 and 3: with 1024-byte blocks the one boundary inside
        // is at byte 1024, 512 bytes into the write.
        let _ = b.write(1, 3, 7, false).discard(0, 8).mark("m").flush();
        let log = log_of(&dir, &b);
        let e = log.entries();
        assert_eq!(tears(&e[0], 1024, 3), [512]);
        assert_eq!(tears(&e[0], 512, 3), [512, 1024]);
        assert_eq!(tears(&e[0], 512, 1), [512]);
        assert_eq!(tears(&e[0], 4096, 3), Vec::<u64>::new());
        assert_eq!(tears(&e[0], 512, 0), Vec::<u64>::new());
        // Not writes: a discard, a mark, a flush.
        for entry in &e[1..] {
            assert_eq!(tears(entry, 512, 3), Vec::<u64>::new());
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_sample_keeps_order_and_is_bounded() {
        let cuts: Vec<Cut> = (0..10).map(Cut::After).collect();
        let mut rng = Rng::new(3);
        assert_eq!(sample(cuts.clone(), 10, &mut rng), cuts);
        let some = sample(cuts.clone(), 4, &mut rng);
        assert_eq!(some.len(), 4);
        assert!(some.windows(2).all(|w| w[0].whole() < w[1].whole()));
        assert!(sample(cuts, 0, &mut rng).is_empty());
    }

    /// A recovery log: what the mount wrote (sector 3), the check's two
    /// cached writes and their flush between the marks, and what the
    /// unmount wrote (sector 0).
    fn recovery_log(dir: &Path) -> PathBuf {
        let mut b = Builder::new(512);
        let _ = b
            .write(3, 1, 9, true)
            .mark(CHECK)
            .write(1, 1, 5, false)
            .write(2, 1, 6, false)
            .flush()
            .mark(CHECKED)
            .write(0, 1, 8, true);
        let path = dir.join("recovery-log");
        std::fs::write(&path, b.bytes()).unwrap();
        path
    }

    fn explore<'a>(
        replayer: &'a Replayer,
        log: &'a Log,
        acks: &'a [()],
        second: Option<Budget>,
    ) -> Explore<'a, ()> {
        Explore {
            replayer,
            log,
            acks,
            from: None,
            note: None,
            second,
            stuck: &|| false,
        }
    }

    #[test]
    fn test_replay_second_crash_cuts_what_the_check_wrote_and_nothing_else() {
        let dir = temp("second");
        let mut b = Builder::new(512);
        let _ = b.mark("a0").write(0, 1, 1, true);
        let log = log_of(&dir, &b);
        let rlog = recovery_log(&dir);
        let replayer = Replayer::new(&dir, 4 * 512);
        let mut first = Vec::new();
        let mut second = Vec::new();
        let report = explore(&replayer, &log, &[()], Some(Budget::new(16, 1_000)))
            .run(
                &mut |image, _| {
                    second.push(sectors(image));
                    Ok(())
                },
                &mut |image, _| {
                    first.push(sectors(image));
                    Ok(Ok(rlog.clone()))
                },
            )
            .unwrap();
        // Two states of the workload, each checked with its writes logged.
        assert_eq!(first, [vec![0, 0, 0, 0], vec![1, 0, 0, 0]]);
        assert_eq!((report.states_checked, report.crash_points), (2, 2));
        // For each: the second cached write alone, then the log entry by
        // entry. The first cached write alone is the log after its first
        // entry, and is not checked twice. The mount's write is in every
        // state, the unmount's in none.
        assert_eq!(report.recovery_states_checked, 8);
        assert_eq!(report.recovery_crash_points, 6);
        assert_eq!(
            &second[4..],
            &[
                vec![1, 0, 6, 9],
                vec![1, 5, 0, 9],
                vec![1, 5, 6, 9],
                vec![1, 5, 6, 9]
            ]
        );
        assert!(report.to_string().contains("8 more after a second crash"));
        for left in ["outage-base.img", "outage-state.img", "outage-second.img"] {
            assert!(!dir.join(left).exists(), "{left} was left behind");
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replay_second_crashes_stay_within_their_budget_and_then_the_check_runs_plain() {
        let dir = temp("budget");
        let mut b = Builder::new(512);
        let _ = b.mark("a0").write(0, 1, 1, true).write(0, 1, 2, true);
        let log = log_of(&dir, &b);
        let rlog = recovery_log(&dir);
        let replayer = Replayer::new(&dir, 4 * 512);
        let (mut logged, mut plain) = (0, 0);
        let report = explore(&replayer, &log, &[()], Some(Budget::new(16, 2)))
            .run(
                &mut |_, _| {
                    plain += 1;
                    Ok(())
                },
                &mut |_, _| {
                    logged += 1;
                    Ok(Ok(rlog.clone()))
                },
            )
            .unwrap();
        // Three states share two second crashes; a state whose share is
        // nothing is checked without logging.
        assert_eq!(report.states_checked, 3);
        assert_eq!(report.recovery_states_checked, 2);
        assert!((1..=2).contains(&logged), "{logged}");
        assert_eq!(plain, 2 + (3 - logged));
        // One subset or tear at most per entry of recovery. The one subset
        // is the first cached write alone, which the log entry by entry
        // has, so each state has the three entries and no more.
        let report = explore(&replayer, &log, &[()], Some(Budget::new(1, 1_000)))
            .run(&mut |_, _| Ok(()), &mut |_, _| Ok(Ok(rlog.clone())))
            .unwrap();
        assert_eq!(report.recovery_states_checked, 3 * 3);
        // Off: the check runs once per state.
        let report = explore(&replayer, &log, &[()], None)
            .run(&mut |_, _| Ok(()), &mut |_, _| {
                panic!("nothing is logged when second crashes are off")
            })
            .unwrap();
        assert_eq!(
            (report.states_checked, report.recovery_states_checked),
            (3, 0)
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replay_check_that_writes_nothing_has_no_second_crash() {
        let dir = temp("readonly");
        let mut b = Builder::new(512);
        let _ = b.mark("a0");
        let log = log_of(&dir, &b);
        let mut r = Builder::new(512);
        let _ = r.write(3, 1, 9, true).mark(CHECK).mark(CHECKED).flush();
        std::fs::write(dir.join("rlog"), r.bytes()).unwrap();
        let replayer = Replayer::new(&dir, 4 * 512);
        let report = explore(&replayer, &log, &[()], Some(Budget::new(16, 100)))
            .run(
                &mut |_, _| panic!("there is no second state to check"),
                &mut |_, _| Ok(Ok(dir.join("rlog"))),
            )
            .unwrap();
        assert_eq!(
            (report.states_checked, report.recovery_states_checked),
            (1, 0)
        );
        // A recovery log without its marks is the harness's own failure.
        let broken = explore(&replayer, &log, &[()], Some(Budget::new(16, 100)))
            .run(&mut |_, _| Ok(()), &mut |_, _| Ok(Ok(dir.join("log"))));
        assert!(matches!(broken, Err(Error::Io(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replay_failure_after_a_second_crash_names_both_crashes() {
        let dir = temp("second-fail");
        let mut b = Builder::new(512);
        let _ = b.mark("a0").write(0, 1, 1, true);
        let log = log_of(&dir, &b);
        let rlog = recovery_log(&dir);
        let replayer = Replayer::new(&dir, 4 * 512);
        let result = explore(&replayer, &log, &[()], Some(Budget::new(16, 1_000))).run(
            // Recovery's second write without its first is the state that
            // fails.
            &mut |image, _| match sectors(image)[..] {
                [_, 0, 6, _] => Err("the second write without the first".to_owned()),
                _ => Ok(()),
            },
            &mut |_, _| Ok(Ok(rlog.clone())),
        );
        let Err(Error::Failed(failure)) = result else {
            panic!("the second crash should fail");
        };
        assert_eq!(failure.message(), "the second write without the first");
        assert_eq!((failure.point(), failure.acknowledged()), (0, 1));
        assert!(failure.lost().is_empty());
        let crash = failure.recovery_crash().unwrap();
        // Recovery logged three entries; the run of two ends at the second.
        assert_eq!((crash.point(), crash.operations()), (1, 3));
        assert!(crash.lost()[0].contains("only [1]"), "{:?}", crash.lost());
        assert!(
            crash.lost()[0].contains("the run starts at entry 0"),
            "{:?}",
            crash.lost()
        );
        assert_eq!(sectors(failure.kept_at().unwrap()), [0, 0, 6, 9]);
        // The image the failure names is the one file that stays.
        assert_eq!(
            failure.kept_at().unwrap().file_name().unwrap(),
            "outage-second.img"
        );
        for gone in ["outage-base.img", "outage-state.img"] {
            assert!(!dir.join(gone).exists(), "{gone} was left behind");
        }
        let text = failure.to_string();
        assert!(text.contains("a crash during recovery"), "{text}");
        assert!(text.contains("    0  write @512 +512"), "{text}");
        // The first check rejecting the state is a plain failure.
        let result = explore(&replayer, &log, &[()], Some(Budget::new(16, 1_000)))
            .run(&mut |_, _| Ok(()), &mut |_, _| Ok(Err("no".to_owned())));
        let Err(Error::Failed(failure)) = result else {
            panic!("the first check should fail");
        };
        assert!(failure.recovery_crash().is_none());
        assert_eq!(sectors(failure.kept_at().unwrap()), [0, 0, 0, 0]);
        assert!(!dir.join("outage-base.img").exists(), "the base was left");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replay_stops_and_keeps_nothing_when_a_state_stays_mounted() {
        let dir = temp("stuck");
        let mut b = Builder::new(512);
        let _ = b.mark("a0").write(0, 1, 1, true).write(1, 1, 2, true);
        let log = log_of(&dir, &b);
        let rlog = recovery_log(&dir);
        let replayer = Replayer::new(&dir, 4 * 512);
        // The second check does not get its state unmounted, with and
        // without second crashes.
        for second in [None, Some(Budget::new(16, 1_000))] {
            let checks = std::cell::Cell::new(0);
            let result = Explore {
                stuck: &|| checks.get() >= 2,
                ..explore(&replayer, &log, &[()], second)
            }
            .run(
                &mut |_, _| {
                    checks.set(checks.get() + 1);
                    if checks.get() >= 2 {
                        Err("could not unmount the state".to_owned())
                    } else {
                        Ok(())
                    }
                },
                &mut |_, _| Ok(Ok(rlog.clone())),
            );
            match result {
                Err(Error::Io(e)) => assert!(e.to_string().contains("unmount"), "{e}"),
                other => panic!("expected an error and no failure, got {other:?}"),
            }
            assert_eq!(checks.get(), 2, "the walk went on");
            for image in ["outage-base.img", "outage-state.img", "outage-second.img"] {
                assert!(!dir.join(image).exists(), "{image} was left");
            }
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_replay_with_a_fault_checks_the_states_from_the_failure_on() {
        let dir = temp("fault");
        let mut b = Builder::new(512);
        // Two values acknowledged, the device fails, a third is pushed
        // anyway; the write still in the cache is logged when the device
        // is removed.
        let _ = b
            .mark("a0")
            .write(0, 1, 1, true)
            .mark("a1")
            .mark(FAULT)
            .mark("a2")
            .write(1, 1, 2, false)
            .mark("dm-log-writes-end");
        let log = log_of(&dir, &b);
        let replayer = Replayer::new(&dir, 2 * 512);
        let mut states = Vec::new();
        let report = Explore {
            replayer: &replayer,
            log: &log,
            acks: &["a", "b", "c"],
            from: Some(FAULT),
            note: Some("the device failed".to_owned()),
            second: None,
            stuck: &|| false,
        }
        .run(
            &mut |image, acked: &[&str]| {
                states.push((sectors(image), acked.len()));
                Ok(())
            },
            &mut |_, _| panic!("not logged"),
        )
        .unwrap();
        assert_eq!(report.states_checked, 4);
        assert_eq!(
            states,
            [
                (vec![1, 0], 2),
                (vec![1, 0], 3),
                (vec![1, 2], 3),
                (vec![1, 2], 3)
            ]
        );
        // Without the mark the run cannot be judged.
        let mut b = Builder::new(512);
        let _ = b.mark("a0");
        let log = log_of(&dir, &b);
        let missing = Explore {
            replayer: &replayer,
            log: &log,
            acks: &[()],
            from: Some(FAULT),
            note: None,
            second: None,
            stuck: &|| false,
        }
        .run(&mut |_, _| Ok(()), &mut |_, _| panic!("not logged"));
        assert!(matches!(missing, Err(Error::Io(_))));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
