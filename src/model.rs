//! The crash model of the simulated disk: what is pending at a crash point,
//! which choices a power cut has, and the disk each choice leaves.

use std::collections::BTreeMap;

use crate::{
    bytes::Bytes,
    disk::{Event, FileOp, Ino, NameOp, Op, Tree},
};

/// When a created, renamed or removed name becomes durable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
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
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    block: u32,
    names: Names,
    stale: bool,
}

impl Default for Model {
    fn default() -> Self {
        Self::strict()
    }
}

impl Model {
    /// 512-byte blocks and [`Names::Strict`]. The default.
    #[must_use]
    pub fn strict() -> Self {
        Self {
            block: 512,
            names: Names::Strict,
            stale: false,
        }
    }

    /// 512-byte blocks and [`Names::Ordered`].
    #[must_use]
    pub fn ordered() -> Self {
        Self {
            block: 512,
            names: Names::Ordered,
            stale: false,
        }
    }

    /// 512-byte blocks and [`Names::Unordered`].
    #[must_use]
    pub fn unordered() -> Self {
        Self {
            block: 512,
            names: Names::Unordered,
            stale: false,
        }
    }

    /// Sets the block size: the unit that reaches the disk whole or not at
    /// all. A write that covers several blocks can be torn between any of
    /// them. `1` tears at any byte; `0` is taken as `1`.
    #[must_use]
    pub fn block(mut self, bytes: u32) -> Self {
        self.block = bytes.max(1);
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
    #[must_use]
    pub fn stale(mut self, on: bool) -> Self {
        self.stale = on;
        self
    }

    /// The block size in bytes.
    #[must_use]
    pub fn block_size(&self) -> u32 {
        self.block
    }

    /// Whether a file that grew can show stale bytes.
    #[must_use]
    pub fn stale_bytes(&self) -> bool {
        self.stale
    }

    /// The rule for names.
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
    /// the length after pending operation `j`.
    Len {
        file: Ino,
        lens: Vec<u64>,
        after: Vec<u32>,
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
}

impl Pending {
    pub(crate) fn new(base: Tree) -> Self {
        Self {
            durable: base,
            files: BTreeMap::new(),
            names: Vec::new(),
            ghosts: BTreeMap::new(),
        }
    }

    /// Takes the next recorded event into account.
    pub(crate) fn advance(&mut self, index: usize, event: &Event, model: &Model) {
        match &event.op {
            Op::File { file, op } => self
                .files
                .entry(*file)
                .or_default()
                .push((index, op.clone())),
            Op::Name(op) => self.names.push((index, op.clone())),
            Op::SyncFile { file } => {
                if let Some(ops) = self.files.remove(file) {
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
            Op::SyncDir { dir } => match model.names {
                Names::Strict | Names::Unordered => self.settle_names(Some(*dir)),
                Names::Ordered => self.settle_names(None),
            },
            Op::Ack => {}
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

    /// Makes durable the pending name changes owned by `dir`, or all of them.
    fn settle_names(&mut self, dir: Option<Ino>) {
        let mut rest = Vec::new();
        for (index, op) in std::mem::take(&mut self.names) {
            if dir.is_none_or(|d| op.owner() == d) {
                self.durable.apply_name(&op);
            } else {
                rest.push((index, op));
            }
        }
        self.names = rest;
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
            let mut blocks: BTreeMap<u64, Vec<u32>> = BTreeMap::new();
            for (j, (_, op)) in ops.iter().enumerate() {
                match op {
                    FileOp::Write { offset, data } => {
                        if !data.is_empty() {
                            let last = offset + data.len() as u64 - 1;
                            for b in offset / block..=last / block {
                                blocks.entry(b).or_default().push(j as u32);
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
            if lens.len() > 1 {
                slots.push(Slot::Len {
                    file: *file,
                    lens,
                    after,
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
        let block = model.block as usize;
        let mut tree = self.durable.clone();

        // Names first, in the order they happened.
        let mut kept: Vec<u32> = Vec::new();
        for (slot, digit) in slots.iter().zip(digits) {
            if let Slot::Names { ops } = slot {
                kept.extend(ops.iter().take(*digit as usize));
            }
        }
        kept.sort_unstable();
        for i in kept {
            if let Some((_, op)) = self.names.get(i as usize) {
                tree.apply_name(op);
            }
        }

        // Then each file with pending operations: its length and its blocks.
        for (file, ops) in &self.files {
            // A copy that shares every chunk no pending block changes.
            let base = self.durable.file(*file).cloned().unwrap_or_default();
            let mut len = base.len();
            let mut bytes = base.clone();
            let stale = slots.iter().zip(digits).any(
                |(slot, digit)| matches!(slot, Slot::Stale { file: f } if f == file && *digit == 1),
            );
            for (slot, digit) in slots.iter().zip(digits) {
                match slot {
                    Slot::Len { file: f, lens, .. } if f == file => {
                        len = lens.get(*digit as usize).copied().unwrap_or(len);
                    }
                    Slot::Block {
                        file: f,
                        block: b,
                        ops: touching,
                    } if f == file && (*digit > 0 || stale) => {
                        let start = b.saturating_mul(block as u64);
                        let mut content = vec![0u8; block];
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

/// Applies the part of `op` that falls in the block starting at `start`.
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
    use std::sync::Arc;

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
        assert_eq!((len.radix(), len.full()), (2, 1));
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
}
