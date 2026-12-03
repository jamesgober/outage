//! The crash model of the simulated disk: what is pending at a crash point,
//! which choices a power cut has, and the disk each choice leaves.

use std::collections::BTreeMap;

use crate::disk::{Event, FileOp, Ino, NameOp, Op, Tree};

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
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Model {
    block: u32,
    names: Names,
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
        }
    }

    /// 512-byte blocks and [`Names::Ordered`].
    #[must_use]
    pub fn ordered() -> Self {
        Self {
            block: 512,
            names: Names::Ordered,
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

    /// The block size in bytes.
    #[must_use]
    pub fn block_size(&self) -> u32 {
        self.block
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
}

impl Slot {
    /// The digit that keeps everything.
    pub(crate) fn full(&self) -> u32 {
        match self {
            Slot::Block { ops, .. } | Slot::Names { ops } => ops.len() as u32,
            Slot::Len { after, .. } => after.last().copied().unwrap_or(0),
        }
    }

    /// How many values the digit can take.
    pub(crate) fn radix(&self) -> u32 {
        match self {
            Slot::Block { ops, .. } | Slot::Names { ops } => ops.len() as u32 + 1,
            Slot::Len { lens, .. } => lens.len() as u32,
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
}

impl Pending {
    pub(crate) fn new(base: Tree) -> Self {
        Self {
            durable: base,
            files: BTreeMap::new(),
            names: Vec::new(),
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
                        self.durable.apply_file(*file, op);
                    }
                }
                if model.names == Names::Ordered {
                    self.settle_names(None);
                }
            }
            Op::SyncDir { dir } => match model.names {
                Names::Strict => self.settle_names(Some(*dir)),
                Names::Ordered => self.settle_names(None),
            },
            Op::Ack => {}
        }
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
            let start = self.durable.file(*file).map_or(0, |f| f.len() as u64);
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
        }
        match model.names {
            Names::Ordered => {
                if !self.names.is_empty() {
                    slots.push(Slot::Names {
                        ops: (0..self.names.len() as u32).collect(),
                    });
                }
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
            let base: Vec<u8> = self
                .durable
                .file(*file)
                .map(|f| f.to_vec())
                .unwrap_or_default();
            let mut len = base.len() as u64;
            let mut bytes = base.clone();
            for (slot, digit) in slots.iter().zip(digits) {
                match slot {
                    Slot::Len { file: f, lens, .. } if f == file => {
                        len = lens.get(*digit as usize).copied().unwrap_or(len);
                    }
                    Slot::Block {
                        file: f,
                        block: b,
                        ops: touching,
                    } if f == file && *digit > 0 => {
                        let start = usize::try_from(*b)
                            .unwrap_or(usize::MAX)
                            .saturating_mul(block);
                        let end = start.saturating_add(block);
                        let mut content = vec![0u8; block];
                        if let Some(old) = base.get(start..end.min(base.len())) {
                            content[..old.len()].copy_from_slice(old);
                        }
                        for j in touching.iter().take(*digit as usize) {
                            if let Some((_, op)) = ops.get(*j as usize) {
                                apply_to_block(&mut content, start as u64, op);
                            }
                        }
                        if bytes.len() < end {
                            bytes.resize(end, 0);
                        }
                        bytes[start..end].copy_from_slice(&content);
                    }
                    _ => {}
                }
            }
            bytes.resize(usize::try_from(len).unwrap_or(usize::MAX), 0);
            if tree.file(*file).is_some() || !tree.nodes.contains_key(file) {
                tree.set_file(*file, bytes);
            }
        }
        tree
    }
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
