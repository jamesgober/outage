//! The simulated disk: its live file tree, the operations recorded on it, and
//! the table of disks that [`crate::fs`] routes paths through.

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::{Component, Path, PathBuf},
    sync::{
        Arc, Mutex, MutexGuard, PoisonError, RwLock,
        atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering},
    },
};

use crate::bytes::Bytes;

/// A file or directory, whatever its name is at the moment.
pub(crate) type Ino = u64;

/// The disk's root directory.
pub(crate) const ROOT: Ino = 1;

#[derive(Clone, Debug)]
pub(crate) enum Node {
    File(Bytes),
    Dir(BTreeMap<String, Ino>),
}

/// One state of the file system: every node, reachable or not.
#[derive(Clone, Debug)]
pub(crate) struct Tree {
    pub(crate) nodes: BTreeMap<Ino, Node>,
}

/// A change to a file's bytes or length.
#[derive(Clone, Debug)]
pub(crate) enum FileOp {
    Write { offset: u64, data: Arc<[u8]> },
    SetLen { len: u64 },
}

/// A change to a directory's names.
#[derive(Clone, Debug)]
pub(crate) enum NameOp {
    /// A new file or directory under `name`.
    Link {
        dir: Ino,
        name: String,
        node: Ino,
        is_dir: bool,
    },
    Unlink {
        dir: Ino,
        name: String,
    },
    /// `node` leaves `from_dir/from` and takes `to_dir/to`, replacing what
    /// was there (`replaced`, when something was).
    Rename {
        from_dir: Ino,
        from: String,
        to_dir: Ino,
        to: String,
        node: Ino,
        replaced: Option<Ino>,
    },
    /// What is left of a rename that replaced `node` under `dir/name`, once
    /// the file it put there has durably moved on: the name no longer holds
    /// `node`. Never recorded; the model makes it from the rename.
    Gone {
        dir: Ino,
        name: String,
        node: Ino,
    },
}

impl NameOp {
    /// The directory whose sync makes this change durable under the strict
    /// rule (a rename's destination).
    pub(crate) fn owner(&self) -> Ino {
        match self {
            NameOp::Link { dir, .. } | NameOp::Unlink { dir, .. } | NameOp::Gone { dir, .. } => {
                *dir
            }
            NameOp::Rename { to_dir, .. } => *to_dir,
        }
    }

    /// The file or directory this change names. A removal names none: it
    /// takes whatever holds the name.
    pub(crate) fn node(&self) -> Option<Ino> {
        match self {
            NameOp::Link { node, .. } | NameOp::Rename { node, .. } => Some(*node),
            NameOp::Unlink { .. } | NameOp::Gone { .. } => None,
        }
    }

    /// What is left for the destination's directory when this change is
    /// passed by a later one of the same node: the file a rename replaced
    /// is still to leave the name.
    pub(crate) fn left_behind(&self) -> Option<NameOp> {
        match self {
            NameOp::Rename {
                to_dir,
                to,
                replaced: Some(replaced),
                ..
            } => Some(NameOp::Gone {
                dir: *to_dir,
                name: to.clone(),
                node: *replaced,
            }),
            _ => None,
        }
    }
}

#[derive(Clone, Debug)]
pub(crate) enum Op {
    File {
        file: Ino,
        op: FileOp,
    },
    Name(NameOp),
    SyncFile {
        file: Ino,
    },
    SyncDir {
        dir: Ino,
    },
    /// A sync of the file that returned an error (a failpoint).
    SyncFailed {
        file: Ino,
    },
    /// The test pushed an acknowledgement.
    Ack,
}

/// One recorded operation and how to show it.
#[derive(Clone, Debug)]
pub(crate) struct Event {
    pub(crate) op: Op,
    pub(crate) what: String,
}

impl Tree {
    pub(crate) fn empty() -> Self {
        let mut nodes = BTreeMap::new();
        let _ = nodes.insert(ROOT, Node::Dir(BTreeMap::new()));
        Self { nodes }
    }

    pub(crate) fn dir(&self, ino: Ino) -> Option<&BTreeMap<String, Ino>> {
        match self.nodes.get(&ino) {
            Some(Node::Dir(d)) => Some(d),
            _ => None,
        }
    }

    /// The directory's names for changing. A directory the tree has not
    /// seen yet is made empty: its own name may still be pending in its
    /// parent while a change inside it is already durable.
    fn dir_mut(&mut self, ino: Ino) -> Option<&mut BTreeMap<String, Ino>> {
        match self
            .nodes
            .entry(ino)
            .or_insert_with(|| Node::Dir(BTreeMap::new()))
        {
            Node::Dir(d) => Some(d),
            Node::File(_) => None,
        }
    }

    pub(crate) fn file(&self, ino: Ino) -> Option<&Bytes> {
        match self.nodes.get(&ino) {
            Some(Node::File(f)) => Some(f),
            _ => None,
        }
    }

    /// The file's bytes for writing; the file is made (empty) if the tree
    /// does not have it yet. `None` if `ino` is a directory.
    pub(crate) fn file_mut(&mut self, ino: Ino) -> Option<&mut Bytes> {
        let node = self
            .nodes
            .entry(ino)
            .or_insert_with(|| Node::File(Bytes::default()));
        match node {
            Node::File(f) => Some(f),
            Node::Dir(_) => None,
        }
    }

    pub(crate) fn set_file(&mut self, ino: Ino, bytes: Bytes) {
        let _ = self.nodes.insert(ino, Node::File(bytes));
    }

    pub(crate) fn lookup(&self, parts: &[String]) -> Option<Ino> {
        let mut at = ROOT;
        for p in parts {
            at = *self.dir(at)?.get(p)?;
        }
        Some(at)
    }

    pub(crate) fn apply_file(&mut self, file: Ino, op: &FileOp) {
        let Some(bytes) = self.file_mut(file) else {
            return;
        };
        match op {
            FileOp::Write { offset, data } => bytes.write_at(*offset, data),
            FileOp::SetLen { len } => bytes.set_len(*len),
        }
    }

    /// Applies a name change. A node the tree has not seen (its creation is
    /// part of this change) is made empty.
    pub(crate) fn apply_name(&mut self, op: &NameOp) {
        match op {
            NameOp::Link {
                dir,
                name,
                node,
                is_dir,
            } => {
                let _ = self.nodes.entry(*node).or_insert_with(|| {
                    if *is_dir {
                        Node::Dir(BTreeMap::new())
                    } else {
                        Node::File(Bytes::default())
                    }
                });
                if let Some(d) = self.dir_mut(*dir) {
                    let _ = d.insert(name.clone(), *node);
                }
            }
            NameOp::Unlink { dir, name } => {
                if let Some(d) = self.dir_mut(*dir) {
                    let _ = d.remove(name);
                }
            }
            NameOp::Rename {
                from_dir,
                from,
                to_dir,
                to,
                node,
                ..
            } => {
                let _ = self
                    .nodes
                    .entry(*node)
                    .or_insert_with(|| Node::File(Bytes::default()));
                if let Some(d) = self.dir_mut(*from_dir) {
                    if d.get(from) == Some(node) {
                        let _ = d.remove(from);
                    }
                }
                if let Some(d) = self.dir_mut(*to_dir) {
                    let _ = d.insert(to.clone(), *node);
                }
            }
            NameOp::Gone { dir, name, node } => {
                if let Some(d) = self.dir_mut(*dir) {
                    if d.get(name) == Some(node) {
                        let _ = d.remove(name);
                    }
                }
            }
        }
    }

    /// The directory this change takes out of the tree when it is applied
    /// now: the one a removal names, or the empty one a rename replaces.
    pub(crate) fn dir_removed_by(&self, op: &NameOp) -> Option<Ino> {
        let (dir, name, keeps) = match op {
            NameOp::Unlink { dir, name } => (dir, name, None),
            NameOp::Rename {
                to_dir, to, node, ..
            } => (to_dir, to, Some(*node)),
            NameOp::Gone { dir, name, node } => {
                return (self.dir(*dir)?.get(name) == Some(node) && self.dir(*node).is_some())
                    .then_some(*node);
            }
            NameOp::Link { .. } => return None,
        };
        let held = *self.dir(*dir)?.get(name)?;
        (Some(held) != keeps && self.dir(held).is_some()).then_some(held)
    }

    /// Applies what is left of a name change once a later change has moved
    /// the same node on: the node exists, and it has left the name this
    /// change took it from. The name this change gave it is not written,
    /// because the later change took it away again, and writing it would
    /// put it over whatever durably holds that name.
    pub(crate) fn apply_name_passed(&mut self, op: &NameOp) {
        match op {
            NameOp::Link { node, is_dir, .. } => {
                let _ = self.nodes.entry(*node).or_insert_with(|| {
                    if *is_dir {
                        Node::Dir(BTreeMap::new())
                    } else {
                        Node::File(Bytes::default())
                    }
                });
            }
            NameOp::Unlink { .. } | NameOp::Gone { .. } => {}
            NameOp::Rename {
                from_dir,
                from,
                node,
                ..
            } => {
                let _ = self
                    .nodes
                    .entry(*node)
                    .or_insert_with(|| Node::File(Bytes::default()));
                if let Some(d) = self.dir_mut(*from_dir) {
                    if d.get(from) == Some(node) {
                        let _ = d.remove(from);
                    }
                }
            }
        }
    }

    /// The directories on the way from `from` down to `to`, `to` included
    /// and `from` not, when `to` is `from` or somewhere under it.
    pub(crate) fn path_down(&self, from: Ino, to: Ino) -> Option<Vec<Ino>> {
        if from == to {
            return Some(Vec::new());
        }
        let mut seen: BTreeSet<Ino> = BTreeSet::from([from]);
        // Each directory to look into, with the way down to it.
        let mut open: Vec<(Ino, Vec<Ino>)> = vec![(from, Vec::new())];
        while let Some((at, path)) = open.pop() {
            for child in self.dir(at)?.values() {
                if self.dir(*child).is_none() || !seen.insert(*child) {
                    continue;
                }
                let mut path = path.clone();
                path.push(*child);
                if *child == to {
                    return Some(path);
                }
                open.push((*child, path));
            }
        }
        None
    }

    /// Every file and directory some directory holds under a name. The
    /// directory need not be reachable itself: a new one whose own name is
    /// still pending holds what was synced into it.
    pub(crate) fn held(&self) -> BTreeSet<Ino> {
        self.nodes
            .values()
            .filter_map(|node| match node {
                Node::Dir(names) => Some(names.values().copied()),
                Node::File(_) => None,
            })
            .flatten()
            .collect()
    }

    /// Every reachable path with its bytes (`None` for a directory), in
    /// path order. Paths use `/`.
    pub(crate) fn walk(&self) -> Vec<(String, Option<&Bytes>)> {
        let mut out = Vec::new();
        self.walk_into(ROOT, String::new(), &mut out, 0);
        out
    }

    fn walk_into<'a>(
        &'a self,
        dir: Ino,
        prefix: String,
        out: &mut Vec<(String, Option<&'a Bytes>)>,
        depth: usize,
    ) {
        // A directory cannot hold itself (rename refuses it); the bound is a
        // backstop, not a limit a test should meet.
        if depth > 4096 {
            return;
        }
        let Some(entries) = self.dir(dir) else {
            return;
        };
        for (name, ino) in entries {
            let path = if prefix.is_empty() {
                name.clone()
            } else {
                format!("{prefix}/{name}")
            };
            match self.nodes.get(ino) {
                Some(Node::File(bytes)) => out.push((path, Some(bytes))),
                Some(Node::Dir(_)) => {
                    out.push((path.clone(), None));
                    self.walk_into(*ino, path, out, depth + 1);
                }
                None => {}
            }
        }
    }

    /// A 128-bit digest of everything reachable: two trees with the same
    /// paths and bytes have the same digest.
    pub(crate) fn digest(&self) -> u128 {
        // FNV-1a, 128 bits: no dependency, and stable across runs.
        const PRIME: u128 = 0x0000_0000_0100_0000_0000_0000_0000_013B;
        let mut h: u128 = 0x6c62_272e_07bb_0142_62b8_2175_6295_c58d;
        let mut eat = |bytes: &[u8]| {
            for b in bytes {
                h ^= u128::from(*b);
                h = h.wrapping_mul(PRIME);
            }
        };
        for (path, bytes) in self.walk() {
            eat(&(path.len() as u64).to_le_bytes());
            eat(path.as_bytes());
            match bytes {
                Some(b) => {
                    eat(&[1]);
                    b.digest_into(&mut eat);
                }
                None => eat(&[2]),
            }
        }
        h
    }
}

/// How a file is opened on the simulated disk.
#[derive(Clone, Copy, Debug, Default)]
pub(crate) struct OpenHow {
    pub(crate) write: bool,
    pub(crate) truncate: bool,
    pub(crate) create: bool,
    pub(crate) create_new: bool,
}

#[derive(Debug)]
struct State {
    live: Tree,
    events: Vec<Event>,
    /// The acknowledgements among `events`.
    acks: usize,
    next: Ino,
}

/// A simulated disk mounted at `root`.
#[derive(Debug)]
pub(crate) struct Disk {
    pub(crate) root: PathBuf,
    state: Mutex<State>,
    /// Cleared when the disk is unmounted (the power is cut): every handle
    /// still open on it fails from then on.
    alive: AtomicBool,
}

fn not_found(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::NotFound,
        format!("outage: no such file or directory: {what}"),
    )
}

fn invalid(why: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, format!("outage: {why}"))
}

fn show(parts: &[String]) -> String {
    if parts.is_empty() {
        ".".to_owned()
    } else {
        parts.join("/")
    }
}

impl Disk {
    fn new(root: PathBuf, live: Tree) -> Arc<Self> {
        let next = live.nodes.keys().next_back().copied().unwrap_or(ROOT) + 1;
        Arc::new(Self {
            root,
            state: Mutex::new(State {
                live,
                events: Vec::new(),
                acks: 0,
                next,
            }),
            alive: AtomicBool::new(true),
        })
    }

    fn state(&self) -> io::Result<MutexGuard<'_, State>> {
        if !self.alive.load(Ordering::Acquire) {
            return Err(io::Error::other(
                "outage: this disk lost power; the handle is from before the crash",
            ));
        }
        Ok(self.state.lock().unwrap_or_else(PoisonError::into_inner))
    }

    /// The recorded operations so far, leaving the record empty.
    pub(crate) fn take_events(&self) -> Vec<Event> {
        let mut s = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        s.acks = 0;
        std::mem::take(&mut s.events)
    }

    pub(crate) fn ack(&self) -> io::Result<()> {
        let mut s = self.state()?;
        let n = s.acks;
        s.acks += 1;
        s.events.push(Event {
            op: Op::Ack,
            what: format!("ack #{n}"),
        });
        Ok(())
    }

    /// The parent directory and last name of `parts`.
    fn parent<'a>(tree: &Tree, parts: &'a [String]) -> io::Result<(Ino, &'a String)> {
        let (name, dirs) = parts
            .split_last()
            .ok_or_else(|| invalid("the disk's root cannot be used here"))?;
        let dir = tree.lookup(dirs).ok_or_else(|| not_found(&show(parts)))?;
        if tree.dir(dir).is_none() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("outage: not a directory: {}", show(dirs)),
            ));
        }
        Ok((dir, name))
    }

    /// Opens `parts`: the node and whether it is a directory.
    pub(crate) fn open(&self, parts: &[String], how: OpenHow) -> io::Result<(Ino, bool)> {
        let mut s = self.state()?;
        if let Some(ino) = s.live.lookup(parts) {
            let is_dir = s.live.dir(ino).is_some();
            if how.create_new {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("outage: already exists: {}", show(parts)),
                ));
            }
            if is_dir && (how.write || how.truncate) {
                return Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    format!("outage: is a directory: {}", show(parts)),
                ));
            }
            if how.truncate && s.live.file(ino).is_some_and(|f| !f.is_empty()) {
                crate::failpoint::hit("outage.fs.set_len")?;
                let op = FileOp::SetLen { len: 0 };
                s.live.apply_file(ino, &op);
                s.events.push(Event {
                    op: Op::File { file: ino, op },
                    what: format!("truncate {} to 0", show(parts)),
                });
            }
            return Ok((ino, is_dir));
        }
        if !(how.create || how.create_new) {
            return Err(not_found(&show(parts)));
        }
        let (dir, name) = Self::parent(&s.live, parts)?;
        crate::failpoint::hit("outage.fs.create")?;
        let node = s.next;
        s.next += 1;
        let op = NameOp::Link {
            dir,
            name: name.clone(),
            node,
            is_dir: false,
        };
        s.live.apply_name(&op);
        s.events.push(Event {
            op: Op::Name(op),
            what: format!("create {}", show(parts)),
        });
        Ok((node, false))
    }

    pub(crate) fn len(&self, ino: Ino) -> io::Result<u64> {
        let s = self.state()?;
        Ok(s.live.file(ino).map_or(0, Bytes::len))
    }

    pub(crate) fn read_at(&self, ino: Ino, offset: u64, buf: &mut [u8]) -> io::Result<usize> {
        let s = self.state()?;
        let Some(bytes) = s.live.file(ino) else {
            return Err(io::Error::new(
                io::ErrorKind::IsADirectory,
                "outage: cannot read a directory",
            ));
        };
        Ok(bytes.read_at(offset, buf))
    }

    /// Writes `data` at `offset`, or at the end of the file when `offset` is
    /// `None`. Returns the offset just past the write.
    pub(crate) fn write_at(
        &self,
        ino: Ino,
        offset: Option<u64>,
        data: &[u8],
        name: &str,
    ) -> io::Result<u64> {
        let mut s = self.state()?;
        let at = match offset {
            Some(at) => at,
            None => s.live.file(ino).map_or(0, Bytes::len),
        };
        let end = at
            .checked_add(data.len() as u64)
            .ok_or_else(|| invalid("write past the largest offset"))?;
        if data.is_empty() {
            return Ok(at);
        }
        // As in `set_len`: a write far past the end would make a file the
        // disk cannot hold.
        if end > (1 << 32) {
            return Err(invalid("a simulated file is limited to 4 GiB"));
        }
        crate::failpoint::hit("outage.fs.write")?;
        let op = FileOp::Write {
            offset: at,
            data: Arc::from(data),
        };
        s.live.apply_file(ino, &op);
        s.events.push(Event {
            op: Op::File { file: ino, op },
            what: format!("write {name} @{at} +{}", data.len()),
        });
        Ok(end)
    }

    pub(crate) fn set_len(&self, ino: Ino, len: u64, name: &str) -> io::Result<()> {
        let mut s = self.state()?;
        if s.live.file(ino).is_some_and(|f| f.len() == len) {
            return Ok(());
        }
        // The simulated disk holds files in memory: refuse a length it could
        // not hold instead of exhausting it.
        if len > (1 << 32) {
            return Err(invalid("a simulated file is limited to 4 GiB"));
        }
        crate::failpoint::hit("outage.fs.set_len")?;
        let op = FileOp::SetLen { len };
        s.live.apply_file(ino, &op);
        s.events.push(Event {
            op: Op::File { file: ino, op },
            what: format!("set_len {name} to {len}"),
        });
        Ok(())
    }

    pub(crate) fn sync(&self, ino: Ino, is_dir: bool, name: &str) -> io::Result<()> {
        let mut s = self.state()?;
        if is_dir {
            crate::failpoint::hit("outage.fs.sync_dir")?;
            s.events.push(Event {
                op: Op::SyncDir { dir: ino },
                what: format!("sync directory {name}"),
            });
        } else {
            if let Err(e) = crate::failpoint::hit("outage.fs.sync") {
                // The one failed operation that is recorded: what a failed
                // sync leaves behind is part of the model.
                s.events.push(Event {
                    op: Op::SyncFailed { file: ino },
                    what: format!("sync {name}, which FAILED"),
                });
                return Err(e);
            }
            s.events.push(Event {
                op: Op::SyncFile { file: ino },
                what: format!("sync {name}"),
            });
        }
        Ok(())
    }

    pub(crate) fn mkdir(&self, parts: &[String], all: bool) -> io::Result<()> {
        let mut s = self.state()?;
        let first = if all { 1 } else { parts.len().max(1) };
        for upto in first..=parts.len() {
            let here = parts.get(..upto).unwrap_or(parts);
            if let Some(ino) = s.live.lookup(here) {
                if s.live.dir(ino).is_some() && all {
                    continue;
                }
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("outage: already exists: {}", show(here)),
                ));
            }
            let (dir, name) = Self::parent(&s.live, here)?;
            crate::failpoint::hit("outage.fs.create")?;
            let node = s.next;
            s.next += 1;
            let op = NameOp::Link {
                dir,
                name: name.clone(),
                node,
                is_dir: true,
            };
            s.live.apply_name(&op);
            s.events.push(Event {
                op: Op::Name(op),
                what: format!("mkdir {}", show(here)),
            });
        }
        if parts.is_empty() && !all {
            return Err(io::Error::new(
                io::ErrorKind::AlreadyExists,
                "outage: the disk's root already exists",
            ));
        }
        Ok(())
    }

    /// Removes a file (`want_dir` false) or an empty directory.
    pub(crate) fn remove(&self, parts: &[String], want_dir: bool) -> io::Result<()> {
        let mut s = self.state()?;
        let (dir, name) = Self::parent(&s.live, parts)?;
        let ino = s
            .live
            .lookup(parts)
            .ok_or_else(|| not_found(&show(parts)))?;
        match (s.live.dir(ino), want_dir) {
            (Some(entries), true) if !entries.is_empty() => {
                return Err(io::Error::new(
                    io::ErrorKind::DirectoryNotEmpty,
                    format!("outage: directory not empty: {}", show(parts)),
                ));
            }
            (Some(_), false) => {
                return Err(io::Error::new(
                    io::ErrorKind::IsADirectory,
                    format!("outage: is a directory: {}", show(parts)),
                ));
            }
            (None, true) => {
                return Err(io::Error::new(
                    io::ErrorKind::NotADirectory,
                    format!("outage: not a directory: {}", show(parts)),
                ));
            }
            _ => {}
        }
        crate::failpoint::hit("outage.fs.remove")?;
        let op = NameOp::Unlink {
            dir,
            name: name.clone(),
        };
        s.live.apply_name(&op);
        s.events.push(Event {
            op: Op::Name(op),
            what: format!(
                "{} {}",
                if want_dir { "rmdir" } else { "unlink" },
                show(parts)
            ),
        });
        Ok(())
    }

    pub(crate) fn rename(&self, from: &[String], to: &[String]) -> io::Result<()> {
        let mut s = self.state()?;
        let (from_dir, from_name) = Self::parent(&s.live, from)?;
        let node = s.live.lookup(from).ok_or_else(|| not_found(&show(from)))?;
        let (to_dir, to_name) = Self::parent(&s.live, to)?;
        if from == to {
            return Ok(());
        }
        let moving_dir = s.live.dir(node).is_some();
        if moving_dir && to.starts_with(from) {
            return Err(invalid("a directory cannot be moved into itself"));
        }
        if let Some(target) = s.live.lookup(to) {
            match (s.live.dir(target), moving_dir) {
                (Some(entries), true) if entries.is_empty() => {}
                (None, false) => {}
                (Some(_), true) => {
                    return Err(io::Error::new(
                        io::ErrorKind::DirectoryNotEmpty,
                        format!("outage: directory not empty: {}", show(to)),
                    ));
                }
                (Some(_), false) => {
                    return Err(io::Error::new(
                        io::ErrorKind::IsADirectory,
                        format!("outage: is a directory: {}", show(to)),
                    ));
                }
                (None, true) => {
                    return Err(io::Error::new(
                        io::ErrorKind::NotADirectory,
                        format!("outage: not a directory: {}", show(to)),
                    ));
                }
            }
        }
        crate::failpoint::hit("outage.fs.rename")?;
        let op = NameOp::Rename {
            from_dir,
            from: from_name.clone(),
            to_dir,
            to: to_name.clone(),
            node,
            replaced: s.live.lookup(to).filter(|held| *held != node),
        };
        s.live.apply_name(&op);
        s.events.push(Event {
            op: Op::Name(op),
            what: format!("rename {} to {}", show(from), show(to)),
        });
        Ok(())
    }

    /// `(is_dir, len)` of what `parts` names.
    pub(crate) fn stat(&self, parts: &[String]) -> io::Result<(bool, u64)> {
        let s = self.state()?;
        let ino = s
            .live
            .lookup(parts)
            .ok_or_else(|| not_found(&show(parts)))?;
        Ok(match s.live.file(ino) {
            Some(f) => (false, f.len()),
            None => (true, 0),
        })
    }

    /// The names in a directory with `(is_dir, len)` of each, in name order.
    pub(crate) fn list(&self, parts: &[String]) -> io::Result<Vec<(String, bool, u64)>> {
        let s = self.state()?;
        let ino = s
            .live
            .lookup(parts)
            .ok_or_else(|| not_found(&show(parts)))?;
        let entries = s.live.dir(ino).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotADirectory,
                format!("outage: not a directory: {}", show(parts)),
            )
        })?;
        Ok(entries
            .iter()
            .map(|(name, child)| match s.live.file(*child) {
                Some(f) => (name.clone(), false, f.len()),
                None => (name.clone(), true, 0),
            })
            .collect())
    }

    /// A copy of the live tree.
    pub(crate) fn snapshot(&self) -> Tree {
        self.state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .live
            .clone()
    }
}

// ----- the table of mounted disks ------------------------------------------------

/// Mounted disks. Zero is the fast path of [`find`]: no lock, straight to
/// the real file system.
static MOUNTED: AtomicUsize = AtomicUsize::new(0);
static DISKS: RwLock<Vec<Arc<Disk>>> = RwLock::new(Vec::new());
static NEXT_ROOT: AtomicU64 = AtomicU64::new(0);

/// A path no test's real files live under: the simulated disk's mount point.
/// Nothing is created there.
pub(crate) fn fresh_root() -> PathBuf {
    let n = NEXT_ROOT.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("outage-disk-{}-{n}", std::process::id()))
}

/// A mounted disk; unmounted (and its handles cut off) when dropped.
#[derive(Debug)]
pub(crate) struct Mount(pub(crate) Arc<Disk>);

impl Mount {
    pub(crate) fn new(root: PathBuf, tree: Tree) -> Self {
        let disk = Disk::new(root, tree);
        DISKS
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .push(Arc::clone(&disk));
        let _ = MOUNTED.fetch_add(1, Ordering::Release);
        Self(disk)
    }
}

impl Drop for Mount {
    fn drop(&mut self) {
        self.0.alive.store(false, Ordering::Release);
        DISKS
            .write()
            .unwrap_or_else(PoisonError::into_inner)
            .retain(|d| !Arc::ptr_eq(d, &self.0));
        let _ = MOUNTED.fetch_sub(1, Ordering::Release);
    }
}

/// The mounted disk `path` is on, and the path's components below its root.
/// `None` for a path on no simulated disk (a real path).
pub(crate) fn find(path: &Path) -> Option<(Arc<Disk>, Vec<String>)> {
    if MOUNTED.load(Ordering::Acquire) == 0 {
        return None;
    }
    // On Windows `\\?\C:\dir` names the same file as `C:\dir`.
    #[cfg(windows)]
    let plain = path
        .to_str()
        .and_then(|s| s.strip_prefix(r"\\?\"))
        .filter(|rest| !rest.starts_with("UNC"))
        .map(PathBuf::from);
    #[cfg(windows)]
    let path = plain.as_deref().unwrap_or(path);
    let disks = DISKS.read().unwrap_or_else(PoisonError::into_inner);
    for disk in disks.iter() {
        let Ok(below) = path.strip_prefix(&disk.root) else {
            continue;
        };
        let mut parts: Vec<String> = Vec::new();
        // A name with a NUL byte is no name, also when a `..` after it
        // takes it out of the path again. The path goes to the real file
        // system, where `std` refuses it before it asks anything.
        let mut nul = false;
        for c in below.components() {
            match c {
                Component::Normal(name) => {
                    let name = name.to_string_lossy().into_owned();
                    nul |= name.contains('\0');
                    parts.push(name);
                }
                Component::ParentDir => {
                    let _ = parts.pop();
                }
                Component::CurDir | Component::RootDir | Component::Prefix(_) => {}
            }
        }
        if nul {
            return None;
        }
        return Some((Arc::clone(disk), parts));
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(p: &str) -> Vec<String> {
        p.split('/')
            .filter(|s| !s.is_empty())
            .map(str::to_owned)
            .collect()
    }

    fn create(d: &Disk, p: &str) -> Ino {
        let how = OpenHow {
            write: true,
            create: true,
            ..OpenHow::default()
        };
        d.open(&parts(p), how).unwrap().0
    }

    #[test]
    fn test_disk_write_read_and_length() {
        let m = Mount::new(fresh_root(), Tree::empty());
        let f = create(&m.0, "a");
        assert_eq!(m.0.write_at(f, Some(2), b"xy", "a").unwrap(), 4);
        assert_eq!(m.0.write_at(f, None, b"z", "a").unwrap(), 5);
        let mut buf = [9u8; 8];
        assert_eq!(m.0.read_at(f, 0, &mut buf).unwrap(), 5);
        assert_eq!(&buf[..5], &[0, 0, b'x', b'y', b'z']);
        assert_eq!(m.0.read_at(f, 99, &mut buf).unwrap(), 0);
        assert_eq!(m.0.len(f).unwrap(), 5);
    }

    #[test]
    fn test_disk_open_missing_without_create_is_not_found() {
        let m = Mount::new(fresh_root(), Tree::empty());
        let e = m.0.open(&parts("nope"), OpenHow::default()).unwrap_err();
        assert_eq!(e.kind(), io::ErrorKind::NotFound);
        let e = m.0.open(
            &parts("no/dir/file"),
            OpenHow {
                create: true,
                ..OpenHow::default()
            },
        );
        assert_eq!(e.unwrap_err().kind(), io::ErrorKind::NotFound);
    }

    #[test]
    fn test_disk_create_new_on_existing_is_already_exists() {
        let m = Mount::new(fresh_root(), Tree::empty());
        let _ = create(&m.0, "a");
        let how = OpenHow {
            create_new: true,
            ..OpenHow::default()
        };
        assert_eq!(
            m.0.open(&parts("a"), how).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    #[test]
    fn test_disk_rename_replaces_and_keeps_the_node() {
        let m = Mount::new(fresh_root(), Tree::empty());
        let a = create(&m.0, "a");
        let _ = create(&m.0, "b");
        let _ = m.0.write_at(a, Some(0), b"new", "a").unwrap();
        m.0.rename(&parts("a"), &parts("b")).unwrap();
        assert!(m.0.stat(&parts("a")).is_err());
        assert_eq!(m.0.stat(&parts("b")).unwrap(), (false, 3));
    }

    #[test]
    fn test_disk_directories_nest_list_and_refuse_bad_removals() {
        let m = Mount::new(fresh_root(), Tree::empty());
        m.0.mkdir(&parts("x/y"), true).unwrap();
        m.0.mkdir(&parts("x/y"), true).unwrap();
        assert_eq!(
            m.0.mkdir(&parts("x"), false).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        let _ = create(&m.0, "x/y/f");
        assert_eq!(
            m.0.list(&parts("x/y")).unwrap(),
            vec![("f".to_owned(), false, 0)]
        );
        assert_eq!(
            m.0.remove(&parts("x/y"), true).unwrap_err().kind(),
            io::ErrorKind::DirectoryNotEmpty
        );
        assert_eq!(
            m.0.remove(&parts("x/y"), false).unwrap_err().kind(),
            io::ErrorKind::IsADirectory
        );
        m.0.remove(&parts("x/y/f"), false).unwrap();
        m.0.remove(&parts("x/y"), true).unwrap();
        assert!(m.0.rename(&parts("x"), &parts("x/inside")).is_err());
    }

    #[test]
    fn test_disk_records_every_change_in_order() {
        let m = Mount::new(fresh_root(), Tree::empty());
        let f = create(&m.0, "a");
        let _ = m.0.write_at(f, None, b"1", "a").unwrap();
        let _ = m.0.write_at(f, None, b"", "a").unwrap();
        m.0.sync(f, false, "a").unwrap();
        m.0.ack().unwrap();
        let what: Vec<String> = m.0.take_events().into_iter().map(|e| e.what).collect();
        assert_eq!(what, ["create a", "write a @0 +1", "sync a", "ack #0"]);
        assert!(m.0.take_events().is_empty());
    }

    #[test]
    fn test_mount_routes_paths_and_cuts_handles_on_drop() {
        let root = fresh_root();
        let m = Mount::new(root.clone(), Tree::empty());
        let (disk, p) = find(&root.join("d").join("..").join("f")).unwrap();
        assert_eq!(p, ["f"]);
        assert!(find(&std::env::temp_dir().join("outage-not-a-disk")).is_none());
        let f = create(&disk, "f");
        drop(m);
        assert!(disk.write_at(f, None, b"x", "f").is_err());
        assert!(find(&root.join("f")).is_none());
    }

    #[test]
    fn test_tree_a_name_inside_a_directory_can_be_applied_before_the_directory_is_linked() {
        let mut t = Tree::empty();
        // `d/f` becomes durable first (d was synced), then `d` itself.
        t.apply_name(&NameOp::Link {
            dir: 5,
            name: "f".into(),
            node: 6,
            is_dir: false,
        });
        assert!(t.walk().is_empty(), "d has no durable name yet");
        t.apply_name(&NameOp::Link {
            dir: ROOT,
            name: "d".into(),
            node: 5,
            is_dir: true,
        });
        let paths: Vec<String> = t.walk().into_iter().map(|(p, _)| p).collect();
        assert_eq!(paths, ["d", "d/f"]);
    }

    #[test]
    fn test_tree_digest_follows_reachable_content_only() {
        let mut a = Tree::empty();
        let mut b = Tree::empty();
        assert_eq!(a.digest(), b.digest());
        a.apply_name(&NameOp::Link {
            dir: ROOT,
            name: "f".into(),
            node: 7,
            is_dir: false,
        });
        b.apply_name(&NameOp::Link {
            dir: ROOT,
            name: "f".into(),
            node: 9,
            is_dir: false,
        });
        assert_eq!(a.digest(), b.digest(), "node numbers are not content");
        a.apply_file(
            7,
            &FileOp::Write {
                offset: 0,
                data: Arc::from(&b"x"[..]),
            },
        );
        assert_ne!(a.digest(), b.digest());
        b.apply_file(
            9,
            &FileOp::Write {
                offset: 0,
                data: Arc::from(&b"x"[..]),
            },
        );
        assert_eq!(a.digest(), b.digest());
        // An unreachable node changes nothing.
        b.apply_file(50, &FileOp::SetLen { len: 3 });
        assert_eq!(a.digest(), b.digest());
    }
}
