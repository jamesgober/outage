//! The crash model of the simulated disk: what is pending at a crash point,
//! which choices a power cut has, and the disk each choice leaves.

use std::{
    collections::{BTreeMap, BTreeSet},
    sync::Arc,
};

use crate::{
    bytes::Bytes,
    disk::{Event, FileOp, Ino, NameOp, Op, Tree},
};

/// When a created, renamed or removed name becomes durable.
///
/// # Examples
///
/// ```
/// use std::{io::Write, path::Path};
/// use outage::{Acks, Model, Names, Outage, fs};
///
/// // A store that syncs its file and never the directory that holds its name.
/// fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
///     let mut file = fs::File::create(dir.join("byte"))?;
///     file.write_all(&[7])?;
///     file.sync_all()?;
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
/// // Strict: the name was never made durable, so a crash can take the file.
/// let strict = Outage::new().model(Model::strict());
/// assert_eq!(Model::strict().names(), Names::Strict);
/// assert!(strict.run(workload, check).is_err());
/// // Ordered: the file's own sync made its name durable too.
/// let ordered = Outage::new().model(Model::ordered());
/// assert_eq!(Model::ordered().names(), Names::Ordered);
/// assert!(ordered.run(workload, check).is_ok());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum Names {
    /// Only when the directory holding the name is synced (for a rename, the
    /// destination directory). At a crash each directory keeps a prefix, in
    /// order, of its own pending name changes, whatever happened to other
    /// directories and to file data.
    ///
    /// This is what POSIX promises and no more. Many file systems do more,
    /// so a failure found under this rule may not reproduce on a given
    /// machine; it is still code relying on something no standard promises.
    Strict,
    /// All pending name changes form one sequence; a sync of any file or
    /// directory makes every earlier name change durable; a crash keeps a
    /// prefix of the rest.
    ///
    /// This is how a file system behaves that journals its metadata in
    /// order and commits the journal on every sync. Use it for code that
    /// has no way to sync a directory (the standard library cannot on
    /// Windows).
    Ordered,
    /// As [`Names::Strict`], a name change is durable only when its
    /// directory is synced; and at a crash a directory keeps any of its
    /// pending name changes, not a prefix of them: a later one can be there
    /// without an earlier one.
    ///
    /// This is a file system that writes its directories in no order, as
    /// one without a journal may (ext2 and FAT promise none). Code that
    /// passes under it relies on no order between two name changes it has
    /// not synced.
    Unordered,
}

/// The rules a crash follows on the simulated disk.
///
/// ```
/// use outage::{Model, Names};
///
/// let model = Model::strict().block(4096);
/// assert_eq!(model.block_size(), 4096);
/// assert_eq!(model.names(), Names::Strict);
/// assert_eq!(Model::ordered().names(), Names::Ordered);
/// assert_eq!(Model::unordered().names(), Names::Unordered);
/// assert!(!model.stale_bytes());
/// assert!(model.stale(true).stale_bytes());
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Model {
    block: u32,
    names: Names,
    stale: bool,
    drops: bool,
}

impl Default for Model {
    fn default() -> Self {
        Self::strict()
    }
}

impl Model {
    /// 512-byte blocks and [`Names::Strict`]. The default.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::{Model, Names};
    ///
    /// let model = Model::strict();
    /// assert_eq!((model.block_size(), model.names()), (512, Names::Strict));
    /// assert_eq!(model, Model::default());
    /// ```
    #[must_use]
    pub fn strict() -> Self {
        Self {
            block: 512,
            names: Names::Strict,
            stale: false,
            drops: true,
        }
    }

    /// 512-byte blocks and [`Names::Ordered`].
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::{Model, Names, Outage};
    ///
    /// let model = Model::ordered();
    /// assert_eq!((model.block_size(), model.names()), (512, Names::Ordered));
    /// // For a store that cannot sync a directory, as on Windows.
    /// let test = Outage::new().model(model);
    /// # let _ = test;
    /// ```
    #[must_use]
    pub fn ordered() -> Self {
        Self {
            block: 512,
            names: Names::Ordered,
            stale: false,
            drops: true,
        }
    }

    /// 512-byte blocks and [`Names::Unordered`].
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::{Model, Names, Outage};
    ///
    /// let model = Model::unordered();
    /// assert_eq!((model.block_size(), model.names()), (512, Names::Unordered));
    /// // For a store that may run where directories are written in no order.
    /// let test = Outage::new().model(model);
    /// # let _ = test;
    /// ```
    #[must_use]
    pub fn unordered() -> Self {
        Self {
            block: 512,
            names: Names::Unordered,
            stale: false,
            drops: true,
        }
    }

    /// Sets the block size: the unit that reaches the disk whole or not at
    /// all. A write that covers several blocks can be torn between any of
    /// them. `1` tears at any byte; `0` is taken as `1`, and a size past
    /// 4 GiB as one block for any write.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::{
    ///     io::{Seek, SeekFrom, Write},
    ///     path::Path,
    /// };
    /// use outage::{Acks, Model, Outage, fs};
    ///
    /// // A page of 1024 bytes, written once and then overwritten in place.
    /// fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    ///     let mut file = fs::File::create(dir.join("page"))?;
    ///     file.write_all(&[1; 1024])?;
    ///     file.sync_all()?;
    ///     fs::File::open(dir)?.sync_all()?;
    ///     acks.push(1);
    ///     file.seek(SeekFrom::Start(0))?;
    ///     file.write_all(&[2; 1024])?;
    ///     file.sync_all()?;
    ///     acks.push(2);
    ///     Ok(())
    /// }
    ///
    /// // The page is version 2, or still version 1 while only 1 is acknowledged.
    /// fn check(dir: &Path, acked: &[u8]) -> Result<(), &'static str> {
    ///     match fs::read(dir.join("page")) {
    ///         Ok(page) if page == [2; 1024] => Ok(()),
    ///         Ok(page) if page == [1; 1024] && acked == [1] => Ok(()),
    ///         _ => Err("the page is not one whole version"),
    ///     }
    /// }
    ///
    /// // Two 512-byte blocks: a crash can keep one and not the other.
    /// assert!(Outage::new().run(workload, check).is_err());
    /// // One block: the write reaches the disk whole or not at all.
    /// let whole = Model::strict().block(1024);
    /// assert!(Outage::new().model(whole).run(workload, check).is_ok());
    /// ```
    #[must_use]
    pub fn block(mut self, bytes: u64) -> Self {
        self.block = u32::try_from(bytes.max(1)).unwrap_or(u32::MAX);
        self
    }

    /// Sets whether a file that grew can show stale bytes (default: no).
    ///
    /// When a crash keeps a file's new length and loses the bytes written
    /// there, those bytes read as zeroes: a file system that never shows a
    /// block it has not written. With `stale(true)` a crash can also leave
    /// what was on the device at that place before: the bytes the file held
    /// there before it was cut shorter, and bytes that have nothing to do
    /// with the file where it never reached. Both are checked, zeroes and
    /// stale bytes.
    ///
    /// Use it for a store that may run on a file system which updates a
    /// file's length before its data is written (ext4 with
    /// `data=writeback`, or one without a journal), and for any store that
    /// reuses a file by cutting it and writing it again: old records that
    /// come back whole are the ones a checksum does not catch.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::{io::Write, path::Path};
    /// use outage::{Acks, Model, Outage, fs};
    ///
    /// // A slot that holds record 1, is emptied, and is written again.
    /// fn workload(dir: &Path, acks: &mut Acks<&'static str>) -> std::io::Result<()> {
    ///     let mut slot = fs::OpenOptions::new()
    ///         .append(true)
    ///         .create(true)
    ///         .open(dir.join("slot"))?;
    ///     slot.write_all(&[1])?;
    ///     slot.sync_all()?;
    ///     fs::File::open(dir)?.sync_all()?;
    ///     slot.set_len(0)?;
    ///     slot.sync_all()?;
    ///     acks.push("emptied");
    ///     slot.write_all(&[2])?;
    ///     Ok(())
    /// }
    ///
    /// // Once emptied, the slot must never read as record 1 again.
    /// fn check(dir: &Path, _acked: &[&str]) -> Result<(), &'static str> {
    ///     match fs::read(dir.join("slot")) {
    ///         Ok(slot) if slot.first() != Some(&1) => Ok(()),
    ///         _ => Err("the old record is back"),
    ///     }
    /// }
    ///
    /// // Lost bytes read as zeroes: the old record cannot come back.
    /// assert!(Outage::new().run(workload, check).is_ok());
    /// // With stale bytes, a crash that keeps the new length and loses the new
    /// // byte shows what the file held there before it was emptied.
    /// let model = Model::strict().stale(true);
    /// assert!(Outage::new().model(model).run(workload, check).is_err());
    /// ```
    #[must_use]
    pub fn stale(mut self, on: bool) -> Self {
        self.stale = on;
        self
    }

    /// Sets what a failed sync does to the writes it was meant to make
    /// durable (default: it drops them).
    ///
    /// A sync fails here when a test arms the failpoint `outage.fs.sync`.
    /// With `true`, the file's unsynced blocks are from then on blocks
    /// nobody is going to write: they may have reached the disk or not, and
    /// a later sync that succeeds does not make them durable unless the
    /// program wrote them again. This is what Linux does (it marks the
    /// pages clean), and it is the reason a store must not sync again and
    /// carry on. With `false` the writes stay as they were, waiting for the
    /// next sync, as on a system that keeps the pages dirty.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::{io::Write, path::Path};
    /// use outage::{
    ///     Acks, Model, Outage,
    ///     failpoint::{self, Action, When},
    ///     fs,
    /// };
    ///
    /// // A store that syncs again when a sync fails, and believes the second answer.
    /// fn workload(dir: &Path, acks: &mut Acks<u8>) -> std::io::Result<()> {
    ///     let mut file = fs::File::create(dir.join("byte"))?;
    ///     fs::File::open(dir)?.sync_all()?;
    ///     file.write_all(&[7])?;
    ///     file.sync_all().or_else(|_| file.sync_all())?;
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
    /// // The file's first sync fails and its second succeeds.
    /// let run = |model: Model| {
    ///     let fail = Action::Error(std::io::ErrorKind::Other);
    ///     let mut scope = failpoint::scope();
    ///     scope.arm("outage.fs.sync", When::Nth(1), fail);
    ///     Outage::new().model(model).run(workload, check)
    /// };
    /// // The failed sync dropped the write, so the second had nothing to write.
    /// assert!(run(Model::strict()).is_err());
    /// // The write stayed pending, and the second sync made it durable.
    /// assert!(run(Model::strict().failed_sync_drops(false)).is_ok());
    /// ```
    #[must_use]
    pub fn failed_sync_drops(mut self, on: bool) -> Self {
        self.drops = on;
        self
    }

    /// The block size in bytes.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Model;
    ///
    /// assert_eq!(Model::strict().block_size(), 512);
    /// assert_eq!(Model::strict().block(4096).block_size(), 4096);
    /// // Zero is taken as one byte.
    /// assert_eq!(Model::strict().block(0).block_size(), 1);
    /// ```
    #[must_use]
    pub fn block_size(&self) -> u64 {
        u64::from(self.block)
    }

    /// Whether a file that grew can show stale bytes.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Model;
    ///
    /// assert!(!Model::strict().stale_bytes());
    /// assert!(Model::strict().stale(true).stale_bytes());
    /// ```
    #[must_use]
    pub fn stale_bytes(&self) -> bool {
        self.stale
    }

    /// Whether a failed sync drops the writes it was meant to make durable.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Model;
    ///
    /// assert!(Model::strict().drops_on_failed_sync());
    /// let keeps = Model::strict().failed_sync_drops(false);
    /// assert!(!keeps.drops_on_failed_sync());
    /// ```
    #[must_use]
    pub fn drops_on_failed_sync(&self) -> bool {
        self.drops
    }

    /// The rule for names.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::{Model, Names};
    ///
    /// assert_eq!(Model::strict().names(), Names::Strict);
    /// assert_eq!(Model::ordered().names(), Names::Ordered);
    /// assert_eq!(Model::unordered().names(), Names::Unordered);
    /// ```
    #[must_use]
    pub fn names(&self) -> Names {
        self.names
    }
}

/// One independent choice a crash has.
#[derive(Debug, Clone)]
pub(crate) enum Slot {
    /// A block keeps the first `digit` of the pending operations in `ops`
    /// (indices into the file's pending list).
    Block {
        file: Ino,
        block: u64,
        ops: Vec<u32>,
    },
    /// A file's length is `lens[digit]`. `after[j]` is the digit that gives
    /// the length after pending operation `j`. The lengths after those are
    /// the ones a crash leaves part-way through one write that grew the
    /// file: `inside[k]` says which write and which block the length
    /// `lens[after_count + k]` ends before, where `after_count` is the
    /// number of lengths that are not inside a write.
    Len {
        file: Ino,
        lens: Vec<u64>,
        after: Vec<u32>,
        inside: Vec<(u32, u64)>,
    },
    /// A directory (or, under the ordered rule, the whole disk) keeps the
    /// first `digit` of the name changes in `ops` (indices into the pending
    /// name list).
    Names { ops: Vec<u32> },
    /// Where a file grew and the bytes written there were lost, the file
    /// reads zeroes (`0`) or what was on the device before (`1`).
    Stale { file: Ino },
}

impl Slot {
    /// The file whose length, block or stale bytes this is a choice about.
    fn file(&self) -> Option<Ino> {
        match self {
            Slot::Block { file, .. } | Slot::Len { file, .. } | Slot::Stale { file } => Some(*file),
            Slot::Names { .. } => None,
        }
    }

    /// The digit that keeps everything.
    pub(crate) fn full(&self) -> u32 {
        match self {
            Slot::Block { ops, .. } | Slot::Names { ops } => ops.len() as u32,
            Slot::Len { after, .. } => after.last().copied().unwrap_or(0),
            // With every write kept there is nothing stale to show, so
            // either digit is the same disk; `1` is the one that differs as
            // soon as something is lost.
            Slot::Stale { .. } => 1,
        }
    }

    /// The digit of the plainest disk: everything kept, zeroes where
    /// nothing was written.
    pub(crate) fn plain(&self) -> u32 {
        match self {
            Slot::Stale { .. } => 0,
            _ => self.full(),
        }
    }

    /// How many values the digit can take.
    pub(crate) fn radix(&self) -> u32 {
        match self {
            Slot::Block { ops, .. } | Slot::Names { ops } => ops.len() as u32 + 1,
            Slot::Len { lens, .. } => lens.len() as u32,
            Slot::Stale { .. } => 2,
        }
    }

    #[cfg(test)]
    pub(crate) fn is_names(&self) -> bool {
        matches!(self, Slot::Names { .. })
    }
}

/// What a crash, or a sync, does with one pending name change.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kept {
    /// It stays pending.
    No,
    /// It is kept as it was recorded.
    Itself,
    /// A later change of the same node is kept: the node exists and has
    /// left where this change took it from.
    Passed,
}

/// The disk as a crash would find it part-way through the record: what is
/// durable, and what is still pending.
#[derive(Debug, Clone)]
pub(crate) struct Pending {
    pub(crate) durable: Tree,
    /// Per file, its pending operations in order, each with its event index.
    pub(crate) files: BTreeMap<Ino, Vec<(usize, FileOp)>>,
    /// Pending name changes in order, each with its event index.
    pub(crate) names: Vec<(usize, NameOp)>,
    /// Per file, what it held before it was durably cut shorter: the bytes
    /// still on the device where it may grow again. Kept only when the
    /// model shows stale bytes.
    ghosts: BTreeMap<Ino, Bytes>,
    /// Per file, how many of its pending operations, from the first, are
    /// what a failed sync dropped: one write per block as the block stood
    /// then (and the length, if it had changed). No later sync settles
    /// them; a block written again is settled with that write.
    pub(crate) dropped: BTreeMap<Ino, usize>,
    /// The events whose writes a failed sync dropped.
    pub(crate) dropped_events: BTreeSet<usize>,
    /// Directories that are durably removed and still own pending name
    /// changes. No sync of them can come any more.
    gone: BTreeSet<Ino>,
    /// The files and directories a crash can still show: the ones some
    /// directory durably holds, and the ones a pending name change names.
    /// Worked out when a write asks, and again after a sync settled names.
    in_reach: Option<BTreeSet<Ino>>,
}

impl Pending {
    pub(crate) fn new(base: Tree) -> Self {
        Self {
            durable: base,
            files: BTreeMap::new(),
            names: Vec::new(),
            ghosts: BTreeMap::new(),
            dropped: BTreeMap::new(),
            dropped_events: BTreeSet::new(),
            gone: BTreeSet::new(),
            in_reach: None,
        }
    }

    /// Whether a crash can still show `file`. A file that was removed, with
    /// the removal durable, is written through its open handle like any
    /// other, and nothing of it can be found afterwards.
    fn in_reach(&mut self, file: Ino) -> bool {
        // A file the durable tree has never had is new, and its name is on
        // the way.
        if !self.durable.nodes.contains_key(&file) {
            return true;
        }
        self.in_reach
            .get_or_insert_with(|| {
                let mut held = self.durable.held();
                held.extend(self.names.iter().filter_map(|(_, op)| op.node()));
                held
            })
            .contains(&file)
    }

    /// Takes the next recorded event into account.
    pub(crate) fn advance(&mut self, index: usize, event: &Event, model: &Model) {
        match &event.op {
            Op::File { file, op } => {
                // What is written to a file no crash can show is not a
                // choice a crash has.
                if self.in_reach(*file) {
                    self.files
                        .entry(*file)
                        .or_default()
                        .push((index, op.clone()));
                }
            }
            Op::Name(op) => {
                if let (Some(held), Some(node)) = (self.in_reach.as_mut(), op.node()) {
                    let _ = held.insert(node);
                }
                self.names.push((index, op.clone()));
            }
            Op::SyncFile { file } => {
                if self.dropped.contains_key(file) {
                    self.settle_what_was_written_again(*file, model);
                } else if let Some(ops) = self.files.remove(file) {
                    for (_, op) in &ops {
                        if model.stale {
                            self.remember(*file, op);
                        }
                        self.durable.apply_file(*file, op);
                    }
                }
                if model.names == Names::Ordered {
                    self.settle_names(None);
                }
            }
            Op::SyncFailed { file } => {
                if model.drops {
                    self.drop_writes(index, *file, u64::from(model.block));
                }
            }
            Op::SyncDir { dir } => match model.names {
                Names::Strict | Names::Unordered => self.settle_names(Some(*dir)),
                Names::Ordered => self.settle_names(None),
            },
            Op::Ack => {}
        }
    }

    /// A sync of `file` failed: its pending operations become one write
    /// per touched block, holding the block as it stands now, which no
    /// later sync settles.
    fn drop_writes(&mut self, index: usize, file: Ino, block: u64) {
        let Some(ops) = self.files.remove(&file) else {
            return;
        };
        let already = self.dropped.remove(&file).unwrap_or(0);
        let base = self.durable.file(file).cloned().unwrap_or_default();
        let mut full = base.clone();
        let mut touched = BTreeSet::new();
        for (j, (event, op)) in ops.iter().enumerate() {
            match op {
                FileOp::Write { offset, data } if !data.is_empty() => {
                    touched.extend(offset / block..=(offset + data.len() as u64 - 1) / block);
                }
                // A cut changes the blocks it takes bytes from, also when
                // the file grows back to its length afterwards.
                FileOp::SetLen { len } if *len < full.len() => {
                    touched.extend(len / block..=(full.len() - 1) / block);
                }
                _ => {}
            }
            apply(&mut full, op);
            if j >= already {
                let _ = self.dropped_events.insert(*event);
            }
        }
        let mut list = Vec::new();
        if full.len() != base.len() {
            list.push((index, FileOp::SetLen { len: full.len() }));
        }
        // One block of zeroes stands for every whole block that holds
        // nothing else: a large file that was cut and grown back without
        // being written has as many of those as it has blocks.
        let mut zeroes: Option<Arc<[u8]>> = None;
        let mut scratch = Vec::new();
        for b in touched {
            let start = b * block;
            if start >= full.len() {
                continue;
            }
            scratch.clear();
            scratch.resize((full.len() - start).min(block) as usize, 0u8);
            let _ = full.read_at(start, &mut scratch);
            let data = if scratch.len() as u64 == block && scratch.iter().all(|byte| *byte == 0) {
                Arc::clone(zeroes.get_or_insert_with(|| Arc::from(scratch.as_slice())))
            } else {
                Arc::from(scratch.as_slice())
            };
            list.push((
                index,
                FileOp::Write {
                    offset: start,
                    data,
                },
            ));
        }
        if !list.is_empty() {
            let _ = self.dropped.insert(file, list.len());
            let _ = self.files.insert(file, list);
        }
    }

    /// A sync of a file some of whose blocks an earlier failed sync
    /// dropped. What was written since becomes durable, with the whole of
    /// each block it touches and the file's length; a dropped block nobody
    /// wrote again stays as it was, on the disk or not.
    fn settle_what_was_written_again(&mut self, file: Ino, model: &Model) {
        let block = u64::from(model.block);
        let Some(ops) = self.files.remove(&file) else {
            let _ = self.dropped.remove(&file);
            return;
        };
        let dropped = self.dropped.remove(&file).unwrap_or(0).min(ops.len());
        if dropped == ops.len() {
            // Nothing was written since: this sync had nothing to write.
            let _ = self.dropped.insert(file, dropped);
            let _ = self.files.insert(file, ops);
            return;
        }
        let base = self.durable.file(file).cloned().unwrap_or_default();
        let mut full = base.clone();
        let mut again = BTreeSet::new();
        for (j, (_, op)) in ops.iter().enumerate() {
            if j >= dropped {
                match op {
                    FileOp::Write { offset, data } if !data.is_empty() => {
                        again.extend(offset / block..=(offset + data.len() as u64 - 1) / block);
                    }
                    FileOp::SetLen { len } if *len < full.len() => {
                        again.extend(len / block..=(full.len() - 1) / block);
                        if model.stale {
                            self.remember(file, op);
                        }
                    }
                    _ => {}
                }
            }
            apply(&mut full, op);
        }
        let mut durable = base;
        durable.set_len(full.len());
        for b in &again {
            let start = b * block;
            if start >= full.len() {
                continue;
            }
            let mut data = vec![0u8; (full.len() - start).min(block) as usize];
            let _ = full.read_at(start, &mut data);
            durable.write_at(start, &data);
        }
        self.durable.set_file(file, durable);
        let rest: Vec<(usize, FileOp)> = ops
            .into_iter()
            .take(dropped)
            .filter_map(|(event, op)| match op {
                FileOp::Write { offset, data }
                    if !again.contains(&(offset / block)) && offset < full.len() =>
                {
                    let keep = (full.len() - offset).min(data.len() as u64) as usize;
                    Some((
                        event,
                        FileOp::Write {
                            offset,
                            data: Arc::from(&data[..keep]),
                        },
                    ))
                }
                _ => None,
            })
            .collect();
        if !rest.is_empty() {
            let _ = self.dropped.insert(file, rest.len());
            let _ = self.files.insert(file, rest);
        }
    }

    /// Before a cut becomes durable: keeps what the file holds, for the
    /// stale bytes of a later growth.
    fn remember(&mut self, file: Ino, op: &FileOp) {
        let FileOp::SetLen { len } = op else {
            return;
        };
        let Some(now) = self.durable.file(file) else {
            return;
        };
        if *len >= now.len() {
            return;
        }
        let ghost = match self.ghosts.remove(&file) {
            Some(older) => older.under(now),
            None => now.clone(),
        };
        let _ = self.ghosts.insert(file, ghost);
    }

    /// Makes durable the pending name changes owned by `dir`, or all of
    /// them, and with each the earlier changes of the node it names.
    fn settle_names(&mut self, dir: Option<Ino>) {
        // Whether every change made durable here was a new name. Then
        // nothing left the tree: each file a crash could show before, it
        // can show still, and none has to be looked for.
        let mut only_new_names = true;
        // Directories whose removal became durable on the way. Each was
        // empty when it was removed, so what it owns had happened, and no
        // sync of it can come any more.
        let mut removed: Vec<Ino> = Vec::new();
        let mut owner = dir;
        // A handle opened before a directory was removed can still sync it.
        // Once the removal is durable that sync decides no more than the
        // removal did.
        let mut synced = dir.is_none_or(|d| !self.gone.contains(&d));
        loop {
            let mut picked: Vec<bool> = self
                .names
                .iter()
                .enumerate()
                .map(|(i, (_, op))| match owner {
                    None => true,
                    Some(d) => op.owner() == d && (synced || !self.moved_out(i, d)),
                })
                .collect();
            // With what has to be durable with them: a move out of a
            // directory whose removal is, and the like. Only a removal or a
            // rename asks for anything of the kind, so a sync that makes
            // nothing but new names durable is spared the copy of the
            // durable tree that working it out takes.
            if !self.only_new_names(&picked) {
                only_new_names = false;
                let _ = self.named(&mut picked, false);
            }
            let kept = self.with_earlier(&picked);
            let mut rest = Vec::new();
            for ((index, op), kept) in std::mem::take(&mut self.names).into_iter().zip(kept) {
                match kept {
                    Kept::Itself => {
                        removed.extend(self.durable.dir_removed_by(&op));
                        self.durable.apply_name(&op);
                    }
                    Kept::Passed => {
                        self.durable.apply_name_passed(&op);
                        // The file a rename replaced is still under the
                        // name: its directory has that left to write.
                        rest.extend(op.left_behind().map(|left| (index, left)));
                    }
                    Kept::No => rest.push((index, op)),
                }
            }
            self.names = rest;
            let Some(next) = removed.pop() else {
                break;
            };
            let _ = self.gone.insert(next);
            owner = Some(next);
            synced = false;
        }
        let names = &self.names;
        self.gone
            .retain(|dir| names.iter().any(|(_, op)| op.owner() == *dir));
        if !only_new_names {
            self.in_reach = None;
            self.forget_removed_files();
        }
    }

    /// The files and directories a crash can still show, worked out anew.
    #[cfg(test)]
    fn reach(&self) -> BTreeSet<Ino> {
        let mut held = self.durable.held();
        held.extend(self.names.iter().filter_map(|(_, op)| op.node()));
        held
    }

    /// Whether the `picked` pending name changes are all new names, with no
    /// removed directory still owning changes. Then they hold together as
    /// they are, and [`Self::named`] has nothing to add to them or take
    /// from them.
    fn only_new_names(&self, picked: &[bool]) -> bool {
        self.gone.is_empty()
            && self
                .names
                .iter()
                .zip(picked)
                .all(|((_, op), picked)| !picked || matches!(op, NameOp::Link { .. }))
    }

    /// Drops what is pending for files that no directory durably holds and
    /// no pending name change names. Nothing can reach them after a crash,
    /// so their blocks are not choices any more.
    fn forget_removed_files(&mut self) {
        if self.files.is_empty() {
            return;
        }
        let linked = self.durable.held();
        let named: BTreeSet<Ino> = self.names.iter().filter_map(|(_, op)| op.node()).collect();
        let removed: Vec<Ino> = self
            .files
            .keys()
            .filter(|file| !linked.contains(file) && !named.contains(file))
            .copied()
            .collect();
        for file in removed {
            let _ = self.files.remove(&file);
            let _ = self.dropped.remove(&file);
            let _ = self.ghosts.remove(&file);
        }
    }

    /// Whether the node of pending name change `i`, which put it in
    /// directory `dir`, has a later pending change that another directory
    /// owns. That directory's sync decides where the node is, so a removal
    /// of `dir` does not.
    fn moved_out(&self, i: usize, dir: Ino) -> bool {
        let Some(node) = self.names.get(i).and_then(|(_, op)| op.node()) else {
            return false;
        };
        self.names
            .iter()
            .skip(i + 1)
            .any(|(_, later)| later.node() == Some(node) && later.owner() != dir)
    }

    /// For each directory and each file or directory that left it while
    /// the pending name changes happened: the last change by which it left.
    /// A rename out of the directory, a removal of the name it had there,
    /// or the end of a name a rename had replaced it under.
    fn left(&self) -> BTreeMap<(Ino, Ino), usize> {
        // The tree as it was when each change happened: the durable one
        // with every pending change before it.
        let mut live = self.durable.clone();
        let mut left = BTreeMap::new();
        for (i, (_, op)) in self.names.iter().enumerate() {
            match op {
                NameOp::Rename { from_dir, node, .. } => {
                    let _ = left.insert((*from_dir, *node), i);
                }
                NameOp::Unlink { dir, name } => {
                    if let Some(held) = live.dir(*dir).and_then(|names| names.get(name)) {
                        let _ = left.insert((*dir, *held), i);
                    }
                }
                NameOp::Gone { dir, node, .. } => {
                    let _ = left.insert((*dir, *node), i);
                }
                NameOp::Link { .. } => {}
            }
            live.apply_name(op);
        }
        left
    }

    /// What becomes of each pending name change when the `picked` ones are
    /// kept. The names of one node are kept in order: a change that is kept
    /// takes with it every earlier pending change of the node it names,
    /// since a file system that writes where a file is now has written that
    /// the file exists and that it left where it was. Without this a rename
    /// into a synced directory would be durable before the create it moved,
    /// and that create would put the old name back when its own directory
    /// was synced.
    fn with_earlier(&self, picked: &[bool]) -> Vec<Kept> {
        let mut moved_on: BTreeSet<Ino> = BTreeSet::new();
        let mut kept = vec![Kept::No; self.names.len()];
        for (i, (_, op)) in self.names.iter().enumerate().rev() {
            let node = op.node();
            if picked.get(i).copied().unwrap_or(false) {
                kept[i] = Kept::Itself;
                if let Some(node) = node {
                    let _ = moved_on.insert(node);
                }
            } else if node.is_some_and(|n| moved_on.contains(&n)) {
                kept[i] = Kept::Passed;
            }
        }
        kept
    }

    /// The names a crash leaves when it keeps the `picked` pending changes,
    /// with `picked` completed so that they hold together:
    ///
    /// - A directory that is removed, or replaced by a rename, was empty.
    ///   What this state still has in it left before the removal. If its
    ///   arrival there is one of the picked changes, the arrival is dropped
    ///   and it is where it was before: it never durably entered. If it was
    ///   durably there, the rename that took it out is kept with the
    ///   removal, as a file system that wrote the removal had written it.
    /// - A directory cannot be inside itself. A kept rename that puts a
    ///   directory under one of its own descendants happened after that
    ///   descendant had moved out, so that move is kept too.
    ///
    /// With `crash` unset this is a sync and not a crash: what a removed
    /// directory owns is being made durable because it happened, so an
    /// arrival there is not dropped.
    ///
    /// [`left`](Self::left) says which change took a file or directory out
    /// of a directory.
    fn named(&self, picked: &mut [bool], crash: bool) -> Tree {
        // Changes this function kept itself. They are not dropped again, so
        // the passes below end.
        let mut forced: BTreeSet<usize> = BTreeSet::new();
        // Every pass starts from the durable tree, so nothing is copied
        // here.
        let mut tree = Tree::empty();
        for _ in 0..=2 * self.names.len() + 1 {
            tree = self.durable.clone();
            // Directories this state has removed, with the ones that were
            // removed before it.
            let mut removed: Vec<Ino> = self.gone.iter().copied().collect();
            // Kept renames of directories: the change, the directory, and
            // the directory it went into.
            let mut moved: Vec<(usize, Ino, Ino)> = Vec::new();
            let kept = self.with_earlier(picked);
            for (i, ((_, op), kept)) in self.names.iter().zip(&kept).enumerate() {
                match kept {
                    Kept::Itself => {
                        removed.extend(tree.dir_removed_by(op));
                        tree.apply_name(op);
                        if let NameOp::Rename { node, to_dir, .. } = op {
                            if tree.dir(*node).is_some() {
                                moved.push((i, *node, *to_dir));
                            }
                        }
                    }
                    Kept::Passed => tree.apply_name_passed(op),
                    Kept::No => {}
                }
            }
            if removed.is_empty() && moved.is_empty() {
                return tree;
            }
            let mut keep: Vec<usize> = Vec::new();
            let mut drop: Vec<usize> = Vec::new();
            let left = if removed.is_empty() {
                BTreeMap::new()
            } else {
                self.left()
            };
            for dir in &removed {
                let Some(names) = tree.dir(*dir) else {
                    continue;
                };
                for node in names.values() {
                    let arrivals: Vec<usize> = self
                        .names
                        .iter()
                        .enumerate()
                        .filter(|(i, (_, op))| {
                            picked.get(*i).copied().unwrap_or(false)
                                && !forced.contains(i)
                                && op.owner() == *dir
                                && op.node() == Some(*node)
                        })
                        .map(|(i, _)| i)
                        .collect();
                    if crash && !arrivals.is_empty() {
                        drop.extend(arrivals);
                        continue;
                    }
                    // What took it out of the directory before the removal:
                    // a rename, or a removal of its own.
                    let out = left.get(&(*dir, *node)).copied();
                    if let Some(j) = out.filter(|j| kept.get(*j) == Some(&Kept::No)) {
                        keep.push(j);
                    }
                }
            }
            for (i, node, into) in moved {
                // A directory that a later kept rename took on is no longer
                // where this one put it, and this one closes no ring.
                let still_there = tree
                    .dir(into)
                    .is_some_and(|names| names.values().any(|held| *held == node));
                if !still_there {
                    continue;
                }
                let Some(path) = tree.path_down(node, into) else {
                    continue;
                };
                // The directory on the way down that moved out before this
                // rename, and whose move the crash took.
                let out = self.names.iter().take(i).rposition(
                    |(_, op)| matches!(op, NameOp::Rename { node: n, .. } if path.contains(n)),
                );
                if let Some(j) = out.filter(|j| kept.get(*j) == Some(&Kept::No)) {
                    keep.push(j);
                    continue;
                }
                // A sync does not drop what it is making durable. Every
                // pending change happened, and the tree they give has no
                // directory inside itself, so one of them took a directory
                // on the way down out of the way: before this rename, or
                // after it and before a rename that is durable already.
                // That move is durable with this rename. Or the directory
                // this rename moved went on to another place before the
                // one it went into was moved under it: then that later
                // move of it is durable, and this rename is a name it has
                // passed through.
                let moves_one_out = |j: usize| {
                    kept.get(j) == Some(&Kept::No)
                        && matches!(self.names.get(j),
                            Some((_, NameOp::Rename { node: n, .. }))
                                if path.contains(n) || (j > i && *n == node))
                };
                // A crash drops the rename instead, unless the rename is
                // one this function kept and will not drop.
                let opens = if crash && !forced.contains(&i) {
                    None
                } else {
                    (0..i)
                        .rev()
                        .chain(i + 1..self.names.len())
                        .find(|j| moves_one_out(*j))
                };
                match opens {
                    Some(j) => keep.push(j),
                    None if !forced.contains(&i) => drop.push(i),
                    None => {}
                }
            }
            if keep.is_empty() && drop.is_empty() {
                return tree;
            }
            for i in drop {
                if let Some(p) = picked.get_mut(i) {
                    *p = false;
                }
            }
            // A change that is kept this way is kept with what its
            // directory changed before it. The directory wrote its changes
            // in order, and an earlier one applied later, at the
            // directory's own sync, would undo this one: a name made and
            // removed again before a rename took it would be removed after
            // the rename.
            for j in keep {
                let Some(owner) = self.names.get(j).map(|(_, op)| op.owner()) else {
                    continue;
                };
                for (i, (_, op)) in self.names.iter().enumerate().take(j + 1) {
                    if op.owner() == owner && kept.get(i) == Some(&Kept::No) {
                        if let Some(p) = picked.get_mut(i) {
                            *p = true;
                        }
                        let _ = forced.insert(i);
                    }
                }
            }
        }
        tree
    }

    /// Whether at least `n` of the pending file operations write bytes.
    /// Stops counting at `n`.
    ///
    /// Each such write is in the list of at least one block, so the states
    /// a crash has here number more than `n`: their count is the product,
    /// over the blocks, of one more than the writes in the block's list.
    pub(crate) fn writes_at_least(&self, n: usize) -> bool {
        self.files
            .values()
            .flatten()
            .filter(|(_, op)| matches!(op, FileOp::Write { data, .. } if !data.is_empty()))
            .nth(n.saturating_sub(1))
            .is_some()
            || n == 0
    }

    /// The choices a crash has right now.
    pub(crate) fn slots(&self, model: &Model) -> Vec<Slot> {
        let block = u64::from(model.block);
        let mut slots = Vec::new();
        for (file, ops) in &self.files {
            let start = self.durable.file(*file).map_or(0, Bytes::len);
            let mut len = start;
            let mut lens = vec![start];
            let mut after = Vec::with_capacity(ops.len());
            // Lengths inside one write: (the write, the block the length
            // ends before, the length).
            let mut partial: Vec<(u32, u64, u64)> = Vec::new();
            let mut blocks: BTreeMap<u64, Vec<u32>> = BTreeMap::new();
            for (j, (_, op)) in ops.iter().enumerate() {
                match op {
                    FileOp::Write { offset, data } => {
                        if !data.is_empty() {
                            let last = offset + data.len() as u64 - 1;
                            let (first_block, last_block) = (offset / block, last / block);
                            for b in first_block..=last_block {
                                blocks.entry(b).or_default().push(j as u32);
                            }
                            if last + 1 > len {
                                // The write grows the file. A file system
                                // moves the length on as the blocks reach
                                // the disk, so a crash can leave it at a
                                // block boundary inside the write: after
                                // the first block, half of them, and all
                                // but the last.
                                let n = last_block - first_block + 1;
                                let mut cuts = vec![1, n / 2, n.saturating_sub(1)];
                                cuts.retain(|c| *c > 0 && *c < n);
                                cuts.dedup();
                                for cut in cuts {
                                    let ends_before = first_block + cut;
                                    let at = ends_before.saturating_mul(block);
                                    if at > len {
                                        partial.push((j as u32, ends_before, at));
                                    }
                                }
                            }
                            len = len.max(last + 1);
                        }
                    }
                    FileOp::SetLen { len: to } => {
                        if *to < len {
                            // The cut blocks lose their bytes past `to`.
                            for b in to / block..=(len - 1) / block {
                                blocks.entry(b).or_default().push(j as u32);
                            }
                        }
                        len = *to;
                    }
                }
                let digit = match lens.iter().position(|l| *l == len) {
                    Some(at) => at,
                    None => {
                        lens.push(len);
                        lens.len() - 1
                    }
                };
                after.push(digit as u32);
            }
            let mut inside = Vec::new();
            for (j, ends_before, at) in partial {
                if !lens.contains(&at) {
                    lens.push(at);
                    inside.push((j, ends_before));
                }
            }
            if lens.len() > 1 {
                slots.push(Slot::Len {
                    file: *file,
                    lens,
                    after,
                    inside,
                });
            }
            for (b, ops) in blocks {
                slots.push(Slot::Block {
                    file: *file,
                    block: b,
                    ops,
                });
            }
            let writes = ops
                .iter()
                .any(|(_, op)| matches!(op, FileOp::Write { data, .. } if !data.is_empty()));
            if model.stale && writes {
                slots.push(Slot::Stale { file: *file });
            }
        }
        match model.names {
            Names::Ordered => {
                if !self.names.is_empty() {
                    slots.push(Slot::Names {
                        ops: (0..self.names.len() as u32).collect(),
                    });
                }
            }
            Names::Unordered => {
                slots.extend((0..self.names.len() as u32).map(|i| Slot::Names { ops: vec![i] }));
            }
            Names::Strict => {
                let mut by_dir: BTreeMap<Ino, Vec<u32>> = BTreeMap::new();
                for (i, (_, op)) in self.names.iter().enumerate() {
                    by_dir.entry(op.owner()).or_default().push(i as u32);
                }
                slots.extend(by_dir.into_values().map(|ops| Slot::Names { ops }));
            }
        }
        slots
    }

    /// The disk a crash leaves when it makes the choices `digits` (one per
    /// slot of [`Self::slots`]).
    pub(crate) fn image(&self, model: &Model, slots: &[Slot], digits: &[u32]) -> Tree {
        self.image_built(model, slots, digits, true)
    }

    /// [`Self::image`]. With `runs`, neighbouring blocks that kept the same
    /// operations are built in one piece, and each file's slots are found
    /// where [`Self::slots`] put them; without, each block is built on its
    /// own and every slot is looked at for every file. The disk is the same
    /// either way, and a test holds the two together.
    fn image_built(&self, model: &Model, slots: &[Slot], digits: &[u32], runs: bool) -> Tree {
        let block = model.block as usize;
        let mut tree = self.durable.clone();

        // Names first, in the order they happened.
        let mut picked = vec![false; self.names.len()];
        for (slot, digit) in slots.iter().zip(digits) {
            if let Slot::Names { ops } = slot {
                for i in ops.iter().take(*digit as usize) {
                    if let Some(p) = picked.get_mut(*i as usize) {
                        *p = true;
                    }
                }
            }
        }
        if !self.names.is_empty() {
            tree = self.named(&mut picked, true);
        }

        // Then each file with pending operations: its length and its blocks.
        // The slots of one file stand together, and the files come in the
        // order of the pending list, so a file's slots are found by walking
        // on from the last file's and not by a search through all of them.
        let mut at = 0usize;
        for (file, ops) in &self.files {
            while slots
                .get(at)
                .is_some_and(|s| s.file().is_some_and(|f| f < *file))
            {
                at += 1;
            }
            let first = at;
            while slots.get(at).is_some_and(|s| s.file() == Some(*file)) {
                at += 1;
            }
            let (slots, digits) = if runs {
                (
                    slots.get(first..at).unwrap_or(&[]),
                    digits.get(first..).unwrap_or(&[]),
                )
            } else {
                (slots, digits)
            };
            // A copy that shares every chunk no pending block changes.
            let base = self.durable.file(*file).cloned().unwrap_or_default();
            let mut len = base.len();
            let mut bytes = base.clone();
            let stale = slots.iter().zip(digits).any(
                |(slot, digit)| matches!(slot, Slot::Stale { file: f } if f == file && *digit == 1),
            );
            // Neighbouring blocks that kept the same operations: the first
            // block, how many, the operations that touch them, how many of
            // those each kept.
            let mut run: Option<(u64, u64, &[u32], u32)> = None;
            // The furthest any byte of the file can be. A block is built up
            // to there and no further, so a block size of gigabytes, set to
            // make every write one block, costs what was written.
            let most = ops.iter().fold(base.len(), |most, (_, op)| match op {
                FileOp::Write { offset, data } => most.max(offset + data.len() as u64),
                FileOp::SetLen { len } => most.max(*len),
            });
            let room = |start: u64, blocks: u64| -> usize {
                most.saturating_sub(start)
                    .min(blocks.saturating_mul(block as u64)) as usize
            };
            let build = |bytes: &mut Bytes, run: Option<(u64, u64, &[u32], u32)>| {
                let Some((first, count, touching, digit)) = run else {
                    return;
                };
                let start = first.saturating_mul(block as u64);
                let mut content = vec![0u8; room(start, count)];
                let _ = base.read_at(start, &mut content);
                for j in touching.iter().take(digit as usize) {
                    if let Some((_, op)) = ops.get(*j as usize) {
                        apply_to_block(&mut content, start, op);
                    }
                }
                bytes.write_at(start, &content);
            };
            for (slot, digit) in slots.iter().zip(digits) {
                match slot {
                    Slot::Len { file: f, lens, .. } if f == file => {
                        len = lens.get(*digit as usize).copied().unwrap_or(len);
                    }
                    Slot::Block {
                        file: f,
                        block: b,
                        ops: touching,
                    } if f == file && *digit > 0 && !stale && runs => {
                        run = match run {
                            Some((first, count, same, kept))
                                if first + count == *b
                                    && kept == *digit
                                    && same == touching.as_slice()
                                    && count < RUN_MOST / block as u64 =>
                            {
                                Some((first, count + 1, same, kept))
                            }
                            other => {
                                build(&mut bytes, other);
                                Some((*b, 1, touching.as_slice(), *digit))
                            }
                        };
                    }
                    Slot::Block {
                        file: f,
                        block: b,
                        ops: touching,
                    } if f == file && (*digit > 0 || stale) => {
                        let start = b.saturating_mul(block as u64);
                        let mut content = vec![0u8; room(start, 1)];
                        let _ = base.read_at(start, &mut content);
                        // Where the file's own bytes end in this block,
                        // going by what the block kept.
                        let mut live = base.len();
                        for j in touching.iter().take(*digit as usize) {
                            if let Some((_, op)) = ops.get(*j as usize) {
                                apply_to_block(&mut content, start, op);
                                live = match op {
                                    FileOp::Write { offset, data } => {
                                        live.max(offset + data.len() as u64)
                                    }
                                    FileOp::SetLen { len } => *len,
                                };
                            }
                        }
                        if stale {
                            // A write the block did not keep had the place
                            // allocated all the same: past the file's own
                            // bytes, what was there before shows.
                            for j in touching.iter().skip(*digit as usize) {
                                if let Some((_, FileOp::Write { offset, data })) =
                                    ops.get(*j as usize)
                                {
                                    let from = (*offset).max(start).max(live);
                                    let to = (offset + data.len() as u64).min(start + block as u64);
                                    if from < to {
                                        let range = (from - start) as usize..(to - start) as usize;
                                        self.stale_bytes(*file, &base, from, &mut content[range]);
                                    }
                                }
                            }
                        }
                        bytes.write_at(start, &content);
                    }
                    _ => {}
                }
            }
            build(&mut bytes, run);
            bytes.set_len(len);
            if tree.file(*file).is_some() || !tree.nodes.contains_key(file) {
                tree.set_file(*file, bytes);
            }
        }
        tree
    }
}

impl Pending {
    /// Fills `out` with what the device holds at `offset` of `file` where
    /// the file has no bytes of its own: what the file held there before a
    /// cut (one still pending, or an earlier durable one), and past that
    /// bytes that are nobody's.
    fn stale_bytes(&self, file: Ino, base: &Bytes, offset: u64, out: &mut [u8]) {
        for (i, byte) in out.iter_mut().enumerate() {
            *byte = noise(file, offset + i as u64);
        }
        if let Some(ghost) = self.ghosts.get(&file) {
            let _ = ghost.read_at(offset, out);
        }
        let _ = base.read_at(offset, out);
    }
}

/// Applies `op` to a file's bytes.
fn apply(bytes: &mut Bytes, op: &FileOp) {
    match op {
        FileOp::Write { offset, data } => bytes.write_at(*offset, data),
        FileOp::SetLen { len } => bytes.set_len(*len),
    }
}

/// A byte that belongs to no file: the same for the same place every time,
/// so a state can be built again.
fn noise(file: Ino, offset: u64) -> u8 {
    let mut z = ((file << 40) ^ (offset / 8)).wrapping_add(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    // Never zero: a stale byte differs from the zero it replaces.
    z.to_le_bytes()[(offset % 8) as usize] | 1
}

/// The most bytes of neighbouring blocks that are built in one piece.
const RUN_MOST: u64 = 4 << 20;

/// Applies the part of `op` that falls in `content`, which starts at
/// `start` in the file: one block, or a run of them.
fn apply_to_block(content: &mut [u8], start: u64, op: &FileOp) {
    let end = start + content.len() as u64;
    match op {
        FileOp::Write { offset, data } => {
            let from = (*offset).max(start);
            let to = (offset + data.len() as u64).min(end);
            if from < to {
                let src = &data[(from - offset) as usize..(to - offset) as usize];
                content[(from - start) as usize..(to - start) as usize].copy_from_slice(src);
            }
        }
        FileOp::SetLen { len } => {
            if *len < end {
                let from = (*len).max(start);
                content[(from - start) as usize..].fill(0);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::disk::ROOT;

    fn ev(op: Op) -> Event {
        Event {
            op,
            what: String::new(),
        }
    }

    fn write(file: Ino, offset: u64, data: &[u8]) -> Event {
        ev(Op::File {
            file,
            op: FileOp::Write {
                offset,
                data: Arc::from(data),
            },
        })
    }

    fn link(name: &str, node: Ino) -> Event {
        ev(Op::Name(NameOp::Link {
            dir: ROOT,
            name: name.into(),
            node,
            is_dir: false,
        }))
    }

    fn run(model: &Model, events: &[Event]) -> Pending {
        let mut p = Pending::new(Tree::empty());
        for (i, e) in events.iter().enumerate() {
            p.advance(i, e, model);
        }
        p
    }

    fn content(tree: &Tree, name: &str) -> Option<Vec<u8>> {
        tree.lookup(&[name.to_owned()])
            .and_then(|i| tree.file(i))
            .map(|f| f.to_vec())
    }

    #[test]
    fn test_model_block_zero_is_one() {
        assert_eq!(Model::strict().block(0).block_size(), 1);
        assert_eq!(Model::default(), Model::strict());
    }

    #[test]
    fn test_pending_file_sync_makes_only_that_file_durable() {
        let m = Model::strict();
        let p = run(
            &m,
            &[
                link("a", 2),
                link("b", 3),
                ev(Op::SyncDir { dir: ROOT }),
                write(2, 0, b"aa"),
                write(3, 0, b"bb"),
                ev(Op::SyncFile { file: 2 }),
            ],
        );
        assert!(p.names.is_empty());
        assert_eq!(p.files.keys().copied().collect::<Vec<_>>(), [3]);
        let slots = p.slots(&m);
        let none = p.image(&m, &slots, &vec![0; slots.len()]);
        assert_eq!(content(&none, "a").unwrap(), b"aa");
        assert_eq!(content(&none, "b").unwrap(), b"");
    }

    #[test]
    fn test_pending_strict_names_need_their_own_directory_sync() {
        let m = Model::strict();
        let p = run(
            &m,
            &[
                link("a", 2),
                write(2, 0, b"x"),
                ev(Op::SyncFile { file: 2 }),
            ],
        );
        assert_eq!(p.names.len(), 1, "a file sync does not settle its name");
        let slots = p.slots(&m);
        assert_eq!(slots.len(), 1);
        let lost = p.image(&m, &slots, &[0]);
        assert!(
            content(&lost, "a").is_none(),
            "synced data, lost name: no file"
        );
        let kept = p.image(&m, &slots, &[1]);
        assert_eq!(content(&kept, "a").unwrap(), b"x");
    }

    #[test]
    fn test_pending_ordered_names_settle_on_any_sync() {
        let m = Model::ordered();
        let p = run(
            &m,
            &[
                link("a", 2),
                write(2, 0, b"x"),
                ev(Op::SyncFile { file: 2 }),
            ],
        );
        assert!(p.names.is_empty());
        assert!(p.slots(&m).is_empty());
    }

    #[test]
    fn test_slots_one_per_block_with_the_writes_that_touch_it() {
        let m = Model::strict().block(4);
        // Bytes 2..10 cover blocks 0, 1, 2; bytes 4..6 touch block 1 again.
        let p = run(&m, &[write(2, 2, &[1; 8]), write(2, 4, &[2; 2])]);
        let slots = p.slots(&m);
        let blocks: Vec<(u64, Vec<u32>)> = slots
            .iter()
            .filter_map(|s| match s {
                Slot::Block { block, ops, .. } => Some((*block, ops.clone())),
                _ => None,
            })
            .collect();
        assert_eq!(blocks, [(0, vec![0]), (1, vec![0, 1]), (2, vec![0])]);
        let len = slots
            .iter()
            .find(|s| matches!(s, Slot::Len { .. }))
            .unwrap();
        // The length before the first write, after both, and inside the
        // first: after its first block and after its second.
        assert_eq!((len.radix(), len.full()), (4, 1));
        let Slot::Len { lens, inside, .. } = len else {
            panic!("not a length: {len:?}");
        };
        assert_eq!(lens, &[0, 10, 4, 8]);
        assert_eq!(inside, &[(0, 1), (0, 2)]);
        assert_eq!(slots.iter().filter(|s| !s.is_names()).count(), 4);
    }

    #[test]
    fn test_image_a_block_never_has_a_later_write_without_an_earlier_one() {
        let m = Model::strict().block(4);
        let p = run(&m, &[write(2, 0, b"AAAA"), write(2, 2, b"BB")]);
        let slots = p.slots(&m);
        // One block, two writes: the block is empty, has A, or has A then B.
        let block = slots
            .iter()
            .position(|s| matches!(s, Slot::Block { .. }))
            .unwrap();
        let len = slots
            .iter()
            .position(|s| matches!(s, Slot::Len { .. }))
            .unwrap();
        let mut seen = Vec::new();
        for v in 0..slots[block].radix() {
            let mut digits = vec![0; slots.len()];
            digits[block] = v;
            digits[len] = slots[len].full();
            let mut tree = p.image(&m, &slots, &digits);
            tree.apply_name(&NameOp::Link {
                dir: ROOT,
                name: "f".into(),
                node: 2,
                is_dir: false,
            });
            seen.push(content(&tree, "f").unwrap());
        }
        assert_eq!(
            seen,
            [b"\0\0\0\0".to_vec(), b"AAAA".to_vec(), b"AABB".to_vec()]
        );
    }

    #[test]
    fn test_image_tears_between_blocks_and_zero_fills_inside_the_length() {
        let m = Model::strict().block(4);
        let p = run(&m, &[write(2, 0, b"abcdefgh")]);
        let slots = p.slots(&m);
        let digits: Vec<u32> = slots
            .iter()
            .map(|s| match s {
                Slot::Len { .. } => s.full(),
                Slot::Block { block: 1, .. } => 1,
                _ => 0,
            })
            .collect();
        let mut tree = p.image(&m, &slots, &digits);
        tree.apply_name(&NameOp::Link {
            dir: ROOT,
            name: "f".into(),
            node: 2,
            is_dir: false,
        });
        assert_eq!(content(&tree, "f").unwrap(), b"\0\0\0\0efgh");
    }

    #[test]
    fn test_image_length_is_chosen_apart_from_the_blocks() {
        let m = Model::strict().block(4);
        let p = run(&m, &[write(2, 0, b"abcdefgh")]);
        let slots = p.slots(&m);
        // Every block kept, the old length: an empty file.
        let digits: Vec<u32> = slots
            .iter()
            .map(|s| {
                if matches!(s, Slot::Len { .. }) {
                    0
                } else {
                    s.full()
                }
            })
            .collect();
        let mut tree = p.image(&m, &slots, &digits);
        tree.apply_name(&NameOp::Link {
            dir: ROOT,
            name: "f".into(),
            node: 2,
            is_dir: false,
        });
        assert_eq!(content(&tree, "f").unwrap(), b"");
    }

    #[test]
    fn test_image_a_cut_zeroes_what_a_later_growth_uncovers() {
        let m = Model::strict().block(4);
        let mut p = run(
            &m,
            &[
                link("f", 2),
                write(2, 0, b"abcdefgh"),
                ev(Op::SyncFile { file: 2 }),
            ],
        );
        p.advance(3, &ev(Op::SyncDir { dir: ROOT }), &m);
        let cut = ev(Op::File {
            file: 2,
            op: FileOp::SetLen { len: 2 },
        });
        let grow = ev(Op::File {
            file: 2,
            op: FileOp::SetLen { len: 8 },
        });
        p.advance(4, &cut, &m);
        p.advance(5, &grow, &m);
        let slots = p.slots(&m);
        let all: Vec<u32> = slots.iter().map(Slot::full).collect();
        assert_eq!(
            content(&p.image(&m, &slots, &all), "f").unwrap(),
            b"ab\0\0\0\0\0\0"
        );
        let none = vec![0; slots.len()];
        assert_eq!(
            content(&p.image(&m, &slots, &none), "f").unwrap(),
            b"abcdefgh"
        );
    }

    #[test]
    fn test_unordered_names_keep_any_of_the_pending_changes() {
        let m = Model::unordered();
        let unlink = ev(Op::Name(NameOp::Unlink {
            dir: ROOT,
            name: "a".into(),
        }));
        let mut p = run(&m, &[link("a", 2), ev(Op::SyncDir { dir: ROOT })]);
        p.advance(2, &link("b", 3), &m);
        p.advance(3, &unlink, &m);
        let slots = p.slots(&m);
        assert_eq!(slots.len(), 2, "one choice for each pending change");
        assert!(slots.iter().all(|s| s.radix() == 2));
        let names = |digits: &[u32]| -> Vec<String> {
            p.image(&m, &slots, digits)
                .walk()
                .into_iter()
                .map(|(path, _)| path)
                .collect()
        };
        assert_eq!(names(&[0, 0]), ["a"]);
        assert_eq!(names(&[1, 0]), ["a", "b"]);
        assert_eq!(names(&[1, 1]), ["b"]);
        // The state no prefix has: the later change without the earlier.
        assert!(names(&[0, 1]).is_empty());
        // The same record under the strict rule: one slot, three states.
        let strict = Model::strict();
        let slots = p.slots(&strict);
        assert_eq!(slots.len(), 1);
        assert_eq!(slots[0].radix(), 3);
        // A directory sync settles them, as under the strict rule; a file
        // sync does not.
        p.advance(4, &ev(Op::SyncFile { file: 3 }), &m);
        assert_eq!(p.names.len(), 2);
        p.advance(5, &ev(Op::SyncDir { dir: ROOT }), &m);
        assert!(p.names.is_empty());
    }

    /// A file cut to nothing durably, then grown by a write that is lost.
    fn cut_and_grown(m: &Model, old: &[u8], new: &[u8]) -> Pending {
        let mut p = run(
            m,
            &[
                link("f", 2),
                write(2, 0, old),
                ev(Op::SyncFile { file: 2 }),
                ev(Op::SyncDir { dir: ROOT }),
                ev(Op::File {
                    file: 2,
                    op: FileOp::SetLen { len: 0 },
                }),
                ev(Op::SyncFile { file: 2 }),
            ],
        );
        p.advance(6, &write(2, 0, new), m);
        p
    }

    fn digits(slots: &[Slot], len: bool, blocks: u32, stale: u32) -> Vec<u32> {
        slots
            .iter()
            .map(|s| match s {
                Slot::Len { .. } if len => s.full(),
                Slot::Block { .. } => blocks.min(s.full()),
                Slot::Stale { .. } => stale,
                _ => 0,
            })
            .collect()
    }

    #[test]
    fn test_stale_bytes_show_what_the_file_held_before_it_was_cut() {
        let m = Model::strict().block(4).stale(true);
        let p = cut_and_grown(&m, b"OLDOLDOL", b"newnew");
        let slots = p.slots(&m);
        assert_eq!(
            slots
                .iter()
                .filter(|s| matches!(s, Slot::Stale { .. }))
                .count(),
            1
        );
        let read = |d: &[u32]| content(&p.image(&m, &slots, d), "f").unwrap();
        // The length kept, no block written: zeroes, or the old bytes.
        assert_eq!(read(&digits(&slots, true, 0, 0)), b"\0\0\0\0\0\0");
        assert_eq!(read(&digits(&slots, true, 0, 1)), b"OLDOLD");
        // Every block written: the new bytes either way.
        assert_eq!(read(&digits(&slots, true, 9, 0)), b"newnew");
        assert_eq!(read(&digits(&slots, true, 9, 1)), b"newnew");
        // The length not kept: an empty file either way.
        assert_eq!(read(&digits(&slots, false, 0, 1)), b"");
        // One block of the two: stale bytes only in the one that was lost.
        let mut torn = digits(&slots, true, 0, 1);
        let first = slots
            .iter()
            .position(|s| matches!(s, Slot::Block { block: 0, .. }))
            .unwrap();
        torn[first] = 1;
        assert_eq!(read(&torn), b"newnLD");
        // Without the option there is no such choice.
        let plain = Model::strict().block(4);
        let p = cut_and_grown(&plain, b"OLDOLDOL", b"newnew");
        assert!(
            p.slots(&plain)
                .iter()
                .all(|s| !matches!(s, Slot::Stale { .. }))
        );
    }

    #[test]
    fn test_stale_bytes_past_anything_the_file_held_are_not_zero_and_not_its_own() {
        let m = Model::strict().block(4).stale(true);
        // The file held 4 bytes; the lost write reaches to 12.
        let p = cut_and_grown(&m, b"OLD!", b"newnewnewnew");
        let slots = p.slots(&m);
        let first = content(&p.image(&m, &slots, &digits(&slots, true, 0, 1)), "f").unwrap();
        assert_eq!(&first[..4], b"OLD!");
        assert!(first[4..].iter().all(|b| *b != 0), "{first:?}");
        // The same bytes every time: a state can be built again.
        let again = content(&p.image(&m, &slots, &digits(&slots, true, 0, 1)), "f").unwrap();
        assert_eq!(first, again);
    }

    #[test]
    fn test_stale_bytes_leave_a_hole_and_an_overwrite_alone() {
        let m = Model::strict().block(4).stale(true);
        let mut p = run(
            &m,
            &[
                link("f", 2),
                write(2, 0, b"abcdefgh"),
                ev(Op::SyncFile { file: 2 }),
                ev(Op::SyncDir { dir: ROOT }),
            ],
        );
        // An overwrite in place that is lost leaves the old bytes, and a
        // length set with no write is a hole: zeroes.
        p.advance(4, &write(2, 0, b"WXYZ"), &m);
        p.advance(
            5,
            &ev(Op::File {
                file: 2,
                op: FileOp::SetLen { len: 16 },
            }),
            &m,
        );
        let slots = p.slots(&m);
        let state = content(&p.image(&m, &slots, &digits(&slots, true, 0, 1)), "f").unwrap();
        assert_eq!(state, b"abcdefgh\0\0\0\0\0\0\0\0");
        // A cut that reached the disk and a write after it that did not:
        // what the cut removed is back.
        let mut p = run(
            &m,
            &[
                link("f", 2),
                write(2, 0, b"abcdefgh"),
                ev(Op::SyncFile { file: 2 }),
                ev(Op::SyncDir { dir: ROOT }),
            ],
        );
        p.advance(
            4,
            &ev(Op::File {
                file: 2,
                op: FileOp::SetLen { len: 2 },
            }),
            &m,
        );
        p.advance(5, &write(2, 2, b"123456"), &m);
        let slots = p.slots(&m);
        // Each block keeps the cut (its first pending operation) and not
        // the write.
        let zeroes = content(&p.image(&m, &slots, &digits(&slots, true, 1, 0)), "f").unwrap();
        assert_eq!(zeroes, b"ab\0\0\0\0\0\0");
        let stale = content(&p.image(&m, &slots, &digits(&slots, true, 1, 1)), "f").unwrap();
        assert_eq!(stale, b"abcdefgh");
    }

    fn failed(file: Ino) -> Event {
        ev(Op::SyncFailed { file })
    }

    fn sync(file: Ino) -> Event {
        ev(Op::SyncFile { file })
    }

    /// Every disk a crash can leave, as the bytes of "f".
    fn states(p: &Pending, m: &Model) -> Vec<Vec<u8>> {
        let slots = p.slots(m);
        let mut digits = vec![0u32; slots.len()];
        let mut out = Vec::new();
        loop {
            let bytes = content(&p.image(m, &slots, &digits), "f").unwrap_or_default();
            if !out.contains(&bytes) {
                out.push(bytes);
            }
            let mut at = 0;
            loop {
                if at == slots.len() {
                    out.sort();
                    return out;
                }
                if digits[at] + 1 < slots[at].radix() {
                    digits[at] += 1;
                    break;
                }
                digits[at] = 0;
                at += 1;
            }
        }
    }

    /// "f" holds "aaaabbbb" durably, with 4-byte blocks.
    fn two_blocks(m: &Model) -> Pending {
        run(
            m,
            &[
                link("f", 2),
                write(2, 0, b"aaaabbbb"),
                sync(2),
                ev(Op::SyncDir { dir: ROOT }),
            ],
        )
    }

    #[test]
    fn test_a_failed_sync_drops_the_writes_and_a_second_sync_does_not_bring_them_back() {
        let m = Model::strict().block(4);
        assert!(m.drops_on_failed_sync());
        let mut p = two_blocks(&m);
        p.advance(4, &write(2, 0, b"AAAA"), &m);
        p.advance(5, &failed(2), &m);
        // The block may have reached the disk or not, as before.
        assert_eq!(states(&p, &m), [b"AAAAbbbb".to_vec(), b"aaaabbbb".to_vec()]);
        assert_eq!(p.dropped.get(&2), Some(&1));
        assert!(p.dropped_events.contains(&4));
        // The same sync again, which succeeds: nothing was written since,
        // so nothing changes.
        p.advance(6, &sync(2), &m);
        assert_eq!(states(&p, &m), [b"AAAAbbbb".to_vec(), b"aaaabbbb".to_vec()]);
        // Where a failed sync keeps the writes, the second sync settles them.
        let keeps = Model::strict().block(4).failed_sync_drops(false);
        let mut p = two_blocks(&keeps);
        p.advance(4, &write(2, 0, b"AAAA"), &keeps);
        p.advance(5, &failed(2), &keeps);
        assert!(p.dropped.is_empty());
        p.advance(6, &sync(2), &keeps);
        assert_eq!(states(&p, &keeps), [b"AAAAbbbb".to_vec()]);
    }

    #[test]
    fn test_a_dropped_block_written_again_is_settled_and_the_others_are_not() {
        let m = Model::strict().block(4);
        let mut p = two_blocks(&m);
        p.advance(4, &write(2, 0, b"AAAABBBB"), &m);
        p.advance(5, &failed(2), &m);
        assert_eq!(p.dropped.get(&2), Some(&2));
        assert_eq!(states(&p, &m).len(), 4);
        // One byte of the first block is written again and synced: the
        // block goes to the disk whole, with what the failed sync dropped.
        p.advance(6, &write(2, 1, b"x"), &m);
        p.advance(7, &sync(2), &m);
        assert_eq!(states(&p, &m), [b"AxAABBBB".to_vec(), b"AxAAbbbb".to_vec()]);
        assert_eq!(p.dropped.get(&2), Some(&1));
        // The other block written again: nothing is left pending.
        p.advance(8, &write(2, 4, b"BBBB"), &m);
        p.advance(9, &sync(2), &m);
        assert_eq!(states(&p, &m), [b"AxAABBBB".to_vec()]);
        assert!(p.dropped.is_empty() && p.files.is_empty());
    }

    #[test]
    fn test_a_dropped_append_can_leave_the_length_without_the_bytes() {
        let m = Model::strict().block(4);
        let mut p = two_blocks(&m);
        p.advance(4, &write(2, 8, b"cccc"), &m);
        p.advance(5, &failed(2), &m);
        p.advance(6, &sync(2), &m);
        // The old file, the new length with nothing in it, or all of it.
        assert_eq!(
            states(&p, &m),
            [
                b"aaaabbbb".to_vec(),
                b"aaaabbbb\0\0\0\0".to_vec(),
                b"aaaabbbbcccc".to_vec()
            ]
        );
        // A later append that is synced makes the length durable. The
        // dropped block is still on the disk or not.
        p.advance(7, &write(2, 12, b"dddd"), &m);
        p.advance(8, &sync(2), &m);
        assert_eq!(
            states(&p, &m),
            [
                b"aaaabbbb\0\0\0\0dddd".to_vec(),
                b"aaaabbbbccccdddd".to_vec()
            ]
        );
        // A second failure takes what was pending then, and keeps the first.
        p.advance(9, &write(2, 16, b"eeee"), &m);
        p.advance(10, &failed(2), &m);
        assert_eq!(p.dropped.get(&2), Some(&3), "the length and two blocks");
        assert!(p.dropped_events.contains(&9) && p.dropped_events.contains(&4));
        // A cut that is synced takes the dropped blocks past it along.
        p.advance(
            11,
            &ev(Op::File {
                file: 2,
                op: FileOp::SetLen { len: 6 },
            }),
            &m,
        );
        p.advance(12, &sync(2), &m);
        assert_eq!(states(&p, &m), [b"aaaabb".to_vec()]);
        assert!(p.dropped.is_empty() && p.files.is_empty());
    }

    #[test]
    fn test_image_rename_is_one_change() {
        let m = Model::strict();
        let mut p = run(
            &m,
            &[
                link("old", 2),
                link("tmp", 3),
                ev(Op::SyncDir { dir: ROOT }),
            ],
        );
        let rename = ev(Op::Name(NameOp::Rename {
            from_dir: ROOT,
            from: "tmp".into(),
            to_dir: ROOT,
            to: "old".into(),
            node: 3,
            replaced: None,
        }));
        p.advance(3, &rename, &m);
        let slots = p.slots(&m);
        assert_eq!(slots.len(), 1);
        let before = p.image(&m, &slots, &[0]);
        assert_eq!(before.lookup(&["old".into()]), Some(2));
        assert_eq!(before.lookup(&["tmp".into()]), Some(3));
        let after = p.image(&m, &slots, &[1]);
        assert_eq!(after.lookup(&["old".into()]), Some(3));
        assert_eq!(after.lookup(&["tmp".into()]), None);
    }

    /// Neighbouring blocks built in one piece give the disk that building
    /// each block on its own gives: random writes and cuts, some synced,
    /// and random choices at the crash.
    #[test]
    fn test_image_built_in_runs_is_the_image_built_block_by_block() {
        let mut rng = crate::rng::Rng::new(0x000B_10C5);
        // Miri gets a handful of rounds.
        let rounds = if cfg!(miri) { 12 } else { 300 };
        for round in 0..rounds {
            let m = Model::strict().block([4, 8, 16][(round % 3) as usize]);
            let mut events = vec![link("f", 2)];
            for _ in 0..rng.below(7) + 1 {
                let event = match rng.below(8) {
                    0 => ev(Op::File {
                        file: 2,
                        op: FileOp::SetLen {
                            len: rng.below(120),
                        },
                    }),
                    1 => ev(Op::SyncFile { file: 2 }),
                    _ => {
                        let len = rng.below(70) as usize + 1;
                        let fill = rng.below(250) as u8 + 1;
                        write(2, rng.below(90), &vec![fill; len])
                    }
                };
                events.push(event);
            }
            let p = run(&m, &events);
            let slots = p.slots(&m);
            for _ in 0..40 {
                let pick = rng.below(4);
                let digits: Vec<u32> = slots
                    .iter()
                    .map(|s| match pick {
                        // Everything kept, and long runs with a break.
                        0 => s.full(),
                        1 if rng.below(8) > 0 => s.full(),
                        _ => rng.below(u64::from(s.radix())) as u32,
                    })
                    .collect();
                let in_runs = p.image_built(&m, &slots, &digits, true);
                let by_block = p.image_built(&m, &slots, &digits, false);
                assert_eq!(
                    content(&in_runs, "f"),
                    content(&by_block, "f"),
                    "round {round}, digits {digits:?}"
                );
                assert_eq!(in_runs.digest(), by_block.digest());
            }
        }
    }

    /// A sync that makes only new names durable skips the working out of
    /// what has to be durable with them. Wherever it does, the working out
    /// changes nothing: random creates, removals, renames and syncs over a
    /// few directories, and at every step each directory's own changes and
    /// all of them.
    #[test]
    fn test_a_sync_of_only_new_names_is_complete_as_it_is() {
        let mut rng = crate::rng::Rng::new(0x0005_E771);
        let rounds = if cfg!(miri) { 3 } else { 600 };
        let (mut skipped, mut worked_out) = (0u32, 0u32);
        for round in 0..rounds {
            let m = if round % 2 == 0 {
                Model::strict()
            } else {
                Model::unordered()
            };
            // Directories 2 and 3 under the root, durable from the start.
            let mut p = run(
                &m,
                &[
                    ev(Op::Name(NameOp::Link {
                        dir: ROOT,
                        name: "d2".into(),
                        node: 2,
                        is_dir: true,
                    })),
                    ev(Op::Name(NameOp::Link {
                        dir: ROOT,
                        name: "d3".into(),
                        node: 3,
                        is_dir: true,
                    })),
                    ev(Op::SyncDir { dir: ROOT }),
                ],
            );
            let dirs = [ROOT, 2, 3];
            let pick = |rng: &mut crate::rng::Rng| dirs[rng.below(3) as usize];
            let mut next: Ino = 10;
            for step in 0..rng.below(14) + 2 {
                let name = format!("n{}", rng.below(4));
                let op = match rng.below(10) {
                    0 => Op::SyncDir {
                        dir: pick(&mut rng),
                    },
                    1 => Op::Name(NameOp::Unlink {
                        dir: pick(&mut rng),
                        name,
                    }),
                    2 | 3 => {
                        next += 1;
                        Op::Name(NameOp::Rename {
                            from_dir: pick(&mut rng),
                            from: name,
                            to_dir: pick(&mut rng),
                            to: format!("n{}", rng.below(4)),
                            node: 10 + rng.below(next - 10) + 1,
                            replaced: None,
                        })
                    }
                    _ => {
                        next += 1;
                        Op::Name(NameOp::Link {
                            dir: pick(&mut rng),
                            name,
                            node: next,
                            is_dir: rng.below(5) == 0,
                        })
                    }
                };
                p.advance(3 + step as usize, &ev(op), &m);
                for owner in [None, Some(ROOT), Some(2), Some(3)] {
                    let picked: Vec<bool> = p
                        .names
                        .iter()
                        .map(|(_, op)| owner.is_none_or(|d| op.owner() == d))
                        .collect();
                    if !p.only_new_names(&picked) {
                        worked_out += 1;
                        continue;
                    }
                    skipped += 1;
                    let mut completed = picked.clone();
                    let _ = p.named(&mut completed, false);
                    assert_eq!(completed, picked, "round {round}, step {step}");
                }
            }
        }
        assert!(
            cfg!(miri) || (skipped > rounds && worked_out > rounds),
            "{skipped} {worked_out}"
        );
    }

    /// A sync that makes only new names durable does not look for files
    /// that left the tree, and keeps what it knew about which files a crash
    /// can show. Both hold after every step of random creates, hard links,
    /// writes, removals, renames and syncs: looking would have found
    /// nothing, and what was kept is what working it out anew gives.
    #[test]
    fn test_a_sync_of_only_new_names_takes_no_file_out_of_reach() {
        let mut rng = crate::rng::Rng::new(0x00F0_26E7);
        let rounds = if cfg!(miri) { 3 } else { 1500 };
        let mut kept_through_a_sync = 0u32;
        for round in 0..rounds {
            let m = match round % 3 {
                0 => Model::strict(),
                1 => Model::ordered(),
                _ => Model::unordered(),
            };
            let mut p = run(
                &m,
                &[
                    ev(Op::Name(NameOp::Link {
                        dir: ROOT,
                        name: "d2".into(),
                        node: 2,
                        is_dir: true,
                    })),
                    ev(Op::SyncDir { dir: ROOT }),
                ],
            );
            let dirs = [ROOT, 2];
            // The live tree, so that the record is one a file system makes:
            // a name is given only where none is, and taken only where one
            // is.
            let mut live: BTreeMap<(Ino, String), Ino> = BTreeMap::new();
            let mut next: Ino = 10;
            for step in 0..rng.below(24) + 4 {
                let dir = dirs[rng.below(2) as usize];
                let name = format!("n{}", rng.below(3));
                let at = (dir, name.clone());
                let op = match rng.below(12) {
                    0 | 1 => Op::SyncDir { dir },
                    2 => match live.remove(&at) {
                        Some(_) => Op::Name(NameOp::Unlink { dir, name }),
                        None => continue,
                    },
                    3 | 4 => {
                        let to = (dirs[rng.below(2) as usize], format!("n{}", rng.below(3)));
                        let Some(node) = live.remove(&at) else {
                            continue;
                        };
                        let replaced = live.insert(to.clone(), node);
                        Op::Name(NameOp::Rename {
                            from_dir: dir,
                            from: name,
                            to_dir: to.0,
                            to: to.1,
                            node,
                            replaced,
                        })
                    }
                    // A second name for a file that has one.
                    5 => {
                        let Some(node) = live.values().nth(rng.below(4) as usize).copied() else {
                            continue;
                        };
                        if live.contains_key(&at) {
                            continue;
                        }
                        let _ = live.insert(at, node);
                        Op::Name(NameOp::Link {
                            dir,
                            name,
                            node,
                            is_dir: false,
                        })
                    }
                    6..=8 => {
                        // A write to a file that has a name, or to one that
                        // was removed while it was open.
                        if next == 10 {
                            continue;
                        }
                        let file = match live.values().nth(rng.below(4) as usize) {
                            Some(node) if rng.below(5) > 0 => *node,
                            _ => 11 + rng.below(next - 10),
                        };
                        Op::File {
                            file,
                            op: FileOp::Write {
                                offset: rng.below(40),
                                data: Arc::from(vec![step as u8; 9]),
                            },
                        }
                    }
                    9 if next > 10 => Op::SyncFile {
                        file: 11 + rng.below(next - 10),
                    },
                    9 => continue,
                    _ => {
                        if live.contains_key(&at) {
                            continue;
                        }
                        next += 1;
                        let _ = live.insert(at, next);
                        Op::Name(NameOp::Link {
                            dir,
                            name,
                            node: next,
                            is_dir: false,
                        })
                    }
                };
                let knew = p.in_reach.is_some();
                let is_sync = matches!(op, Op::SyncDir { .. } | Op::SyncFile { .. });
                p.advance(2 + step as usize, &ev(op), &m);
                if let Some(kept) = &p.in_reach {
                    assert_eq!(*kept, p.reach(), "round {round}, step {step}");
                    kept_through_a_sync += u32::from(knew && is_sync);
                }
                let mut looked = p.clone();
                looked.forget_removed_files();
                assert_eq!(
                    looked.files.keys().collect::<Vec<_>>(),
                    p.files.keys().collect::<Vec<_>>(),
                    "round {round}, step {step}"
                );
            }
        }
        assert!(
            cfg!(miri) || kept_through_a_sync > rounds / 4,
            "{kept_through_a_sync}"
        );
    }

    /// The same with several files, some of them with nothing a crash can
    /// choose about, under each name rule and with stale bytes: the builder
    /// that walks each file's own slots gives the disk that the one looking
    /// at every slot for every file gives.
    #[test]
    fn test_image_built_from_each_files_own_slots_is_the_image_built_from_all() {
        let mut rng = crate::rng::Rng::new(0x0510_75E7);
        let rounds = if cfg!(miri) { 2 } else { 400 };
        let names = ["a", "b", "c", "d", "e"];
        for round in 0..rounds {
            let m = match round % 4 {
                0 => Model::strict(),
                1 => Model::ordered(),
                2 => Model::unordered(),
                _ => Model::strict().stale(true),
            }
            .block([8, 16][(round % 2) as usize]);
            let mut events: Vec<Event> = names
                .iter()
                .enumerate()
                .map(|(i, name)| link(name, 2 + i as Ino))
                .collect();
            for _ in 0..rng.below(14) + 2 {
                let file = 2 + rng.below(names.len() as u64);
                let event = match rng.below(10) {
                    0 => ev(Op::File {
                        file,
                        op: FileOp::SetLen {
                            len: rng.below(100),
                        },
                    }),
                    1 => ev(Op::SyncFile { file }),
                    // A write of nothing: pending, and no choice for a crash.
                    2 => write(file, rng.below(60), &[]),
                    _ => {
                        let len = rng.below(40) as usize + 1;
                        let fill = rng.below(250) as u8 + 1;
                        write(file, rng.below(60), &vec![fill; len])
                    }
                };
                events.push(event);
            }
            let p = run(&m, &events);
            let slots = p.slots(&m);
            for _ in 0..30 {
                let pick = rng.below(4);
                let digits: Vec<u32> = slots
                    .iter()
                    .map(|s| match pick {
                        0 => s.full(),
                        1 if rng.below(8) > 0 => s.full(),
                        _ => rng.below(u64::from(s.radix())) as u32,
                    })
                    .collect();
                let own = p.image_built(&m, &slots, &digits, true);
                let all = p.image_built(&m, &slots, &digits, false);
                for name in names {
                    assert_eq!(
                        content(&own, name),
                        content(&all, name),
                        "round {round}, file {name}, digits {digits:?}"
                    );
                }
                assert_eq!(own.digest(), all.digest(), "round {round}");
            }
        }
    }
}
