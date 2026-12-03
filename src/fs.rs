//! A stand-in for the part of [`std::fs`] that storage code uses.
//!
//! The code under test swaps one import when it is built with `--cfg outage`:
//!
//! ```ignore
//! #[cfg(not(outage))]
//! use std::fs;
//! #[cfg(outage)]
//! use outage::fs;
//! ```
//!
//! A path under a simulated disk (the directory a test's workload and check
//! receive) is served by that disk, and every change is recorded. Any other
//! path goes to the real `std::fs`, unchanged.
//!
//! ```
//! use std::io::Write;
//!
//! // A real path: this is `std::fs` underneath.
//! let dir = std::env::temp_dir().join(format!("outage-doc-{}", std::process::id()));
//! outage::fs::create_dir_all(&dir)?;
//! let mut file = outage::fs::File::create(dir.join("a"))?;
//! file.write_all(b"hello")?;
//! file.sync_all()?;
//! assert_eq!(outage::fs::read(dir.join("a"))?, b"hello");
//! outage::fs::remove_dir_all(&dir)?;
//! # Ok::<(), std::io::Error>(())
//! ```
//!
//! # What differs from `std::fs`
//!
//! - On a simulated disk a directory can be opened with [`File::open`] on
//!   every host, so that it can be synced. On a real Windows path the open
//!   fails as it does in `std`.
//! - The simulated disk has POSIX name rules on every host: renaming over an
//!   open file and removing an open file succeed.
//! - [`Metadata`] and [`FileType`] are this module's own types and carry the
//!   length and the kind only.
//! - Links, permissions, timestamps and locks are not here. Code that needs
//!   them keeps calling `std::fs` for those and outage does not see it.
//! - `Path::exists`, `Path::is_dir` and `Path::metadata` call `std::fs`
//!   directly and never see a simulated disk. Use [`exists`] and
//!   [`metadata`].

use std::{
    ffi::OsString,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
};

use crate::disk::{self, Disk, Ino, OpenHow};

// ----- File ------------------------------------------------------------------------

/// A file, or on a simulated disk a directory opened to be synced.
///
/// Mirrors [`std::fs::File`]: [`Read`], [`Write`] and [`Seek`] for `File` and
/// `&File`, and positioned I/O through the standard extension traits
/// (`std::os::unix::fs::FileExt`, `std::os::windows::fs::FileExt`).
#[derive(Debug)]
pub struct File(Inner);

#[derive(Debug)]
enum Inner {
    Real(std::fs::File),
    Sim(Sim),
}

#[derive(Debug)]
struct Sim {
    disk: Arc<Disk>,
    ino: Ino,
    is_dir: bool,
    pos: AtomicU64,
    read: bool,
    write: bool,
    append: bool,
    /// The path below the disk's root, for the record.
    name: String,
}

fn denied(what: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::PermissionDenied,
        format!("outage: the file was not opened for {what}"),
    )
}

impl Sim {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        if !self.read {
            return Err(denied("reading"));
        }
        self.disk.read_at(self.ino, offset, buf)
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
        if !self.write {
            return Err(denied("writing"));
        }
        let _end = self
            .disk
            .write_at(self.ino, Some(offset), buf, &self.name)?;
        Ok(buf.len())
    }

    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.read_at(buf, self.pos.load(Ordering::Acquire))?;
        let _ = self.pos.fetch_add(n as u64, Ordering::AcqRel);
        Ok(n)
    }

    fn write(&self, buf: &[u8]) -> io::Result<usize> {
        if !self.write {
            return Err(denied("writing"));
        }
        let at = (!self.append).then(|| self.pos.load(Ordering::Acquire));
        let end = self.disk.write_at(self.ino, at, buf, &self.name)?;
        self.pos.store(end, Ordering::Release);
        Ok(buf.len())
    }

    fn seek(&self, to: SeekFrom) -> io::Result<u64> {
        let base = match to {
            SeekFrom::Start(n) => {
                self.pos.store(n, Ordering::Release);
                return Ok(n);
            }
            SeekFrom::End(_) => self.disk.len(self.ino)?,
            SeekFrom::Current(_) => self.pos.load(Ordering::Acquire),
        };
        let (SeekFrom::End(delta) | SeekFrom::Current(delta)) = to else {
            return Ok(base);
        };
        let target = base.checked_add_signed(delta).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                "outage: seek before the start of the file",
            )
        })?;
        self.pos.store(target, Ordering::Release);
        Ok(target)
    }
}

impl File {
    /// Opens a file for reading, as [`std::fs::File::open`].
    ///
    /// # Errors
    ///
    /// As `std`: the file does not exist, or cannot be opened.
    pub fn open<P: AsRef<Path>>(path: P) -> io::Result<File> {
        OpenOptions::new().read(true).open(path)
    }

    /// Creates a file or empties an existing one, opened for writing, as
    /// [`std::fs::File::create`].
    ///
    /// # Errors
    ///
    /// As `std`: the directory does not exist, or the file cannot be made.
    pub fn create<P: AsRef<Path>>(path: P) -> io::Result<File> {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .open(path)
    }

    /// Creates a file that must not exist yet, opened for reading and
    /// writing, as [`std::fs::File::create_new`].
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::AlreadyExists`] if the path is taken; otherwise as
    /// [`File::create`].
    pub fn create_new<P: AsRef<Path>>(path: P) -> io::Result<File> {
        OpenOptions::new()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)
    }

    /// A blank [`OpenOptions`], as [`std::fs::File::options`].
    #[must_use]
    pub fn options() -> OpenOptions {
        OpenOptions::new()
    }

    /// Makes the file's bytes and length durable. On a simulated disk a
    /// directory handle makes that directory's names durable.
    ///
    /// # Errors
    ///
    /// The real file system's error; on a simulated disk, an armed
    /// `outage.fs.sync` or `outage.fs.sync_dir` failpoint, or a handle from
    /// before a crash.
    pub fn sync_all(&self) -> io::Result<()> {
        match &self.0 {
            Inner::Real(f) => f.sync_all(),
            Inner::Sim(s) => s.disk.sync(s.ino, s.is_dir, &s.name),
        }
    }

    /// As [`File::sync_all`]: the simulated disk does not tell the two
    /// apart, because it does not model timestamps or permissions.
    ///
    /// # Errors
    ///
    /// As [`File::sync_all`].
    pub fn sync_data(&self) -> io::Result<()> {
        match &self.0 {
            Inner::Real(f) => f.sync_data(),
            Inner::Sim(s) => s.disk.sync(s.ino, s.is_dir, &s.name),
        }
    }

    /// Cuts or grows the file to `size` bytes; new bytes read as zero.
    ///
    /// # Errors
    ///
    /// The file is not open for writing, or the real file system refuses.
    pub fn set_len(&self, size: u64) -> io::Result<()> {
        match &self.0 {
            Inner::Real(f) => f.set_len(size),
            Inner::Sim(s) if s.write => s.disk.set_len(s.ino, size, &s.name),
            Inner::Sim(_) => Err(denied("writing")),
        }
    }

    /// The file's length and kind.
    ///
    /// # Errors
    ///
    /// The real file system's error, or a handle from before a crash.
    pub fn metadata(&self) -> io::Result<Metadata> {
        match &self.0 {
            Inner::Real(f) => f.metadata().map(Metadata::real),
            Inner::Sim(s) => Ok(Metadata::sim(s.is_dir, s.disk.len(s.ino)?)),
        }
    }

    /// A second handle to the same file. On a simulated disk the two handles
    /// keep separate positions.
    ///
    /// # Errors
    ///
    /// The real file system's error.
    pub fn try_clone(&self) -> io::Result<File> {
        match &self.0 {
            Inner::Real(f) => f.try_clone().map(|f| File(Inner::Real(f))),
            Inner::Sim(s) => Ok(File(Inner::Sim(Sim {
                disk: Arc::clone(&s.disk),
                ino: s.ino,
                is_dir: s.is_dir,
                pos: AtomicU64::new(s.pos.load(Ordering::Acquire)),
                read: s.read,
                write: s.write,
                append: s.append,
                name: s.name.clone(),
            }))),
        }
    }
}

impl Read for &File {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        match &self.0 {
            Inner::Real(f) => (&mut &*f).read(buf),
            Inner::Sim(s) => s.read(buf),
        }
    }
}

impl Write for &File {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        match &self.0 {
            Inner::Real(f) => (&mut &*f).write(buf),
            Inner::Sim(s) => s.write(buf),
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        match &self.0 {
            Inner::Real(f) => (&mut &*f).flush(),
            Inner::Sim(_) => Ok(()),
        }
    }
}

impl Seek for &File {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        match &self.0 {
            Inner::Real(f) => (&mut &*f).seek(pos),
            Inner::Sim(s) => s.seek(pos),
        }
    }
}

impl Read for File {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        (&mut &*self).read(buf)
    }
}

impl Write for File {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        (&mut &*self).write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        (&mut &*self).flush()
    }
}

impl Seek for File {
    fn seek(&mut self, pos: SeekFrom) -> io::Result<u64> {
        (&mut &*self).seek(pos)
    }
}

impl From<std::fs::File> for File {
    fn from(file: std::fs::File) -> Self {
        File(Inner::Real(file))
    }
}

#[cfg(unix)]
impl std::os::unix::fs::FileExt for File {
    fn read_at(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        match &self.0 {
            Inner::Real(f) => f.read_at(buf, offset),
            Inner::Sim(s) => s.read_at(buf, offset),
        }
    }

    fn write_at(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
        match &self.0 {
            Inner::Real(f) => f.write_at(buf, offset),
            Inner::Sim(s) => s.write_at(buf, offset),
        }
    }
}

#[cfg(windows)]
impl std::os::windows::fs::FileExt for File {
    fn seek_read(&self, buf: &mut [u8], offset: u64) -> io::Result<usize> {
        match &self.0 {
            Inner::Real(f) => f.seek_read(buf, offset),
            Inner::Sim(s) => s.read_at(buf, offset),
        }
    }

    fn seek_write(&self, buf: &[u8], offset: u64) -> io::Result<usize> {
        match &self.0 {
            Inner::Real(f) => f.seek_write(buf, offset),
            Inner::Sim(s) => s.write_at(buf, offset),
        }
    }
}

// ----- OpenOptions -----------------------------------------------------------------

/// How a file is opened, as [`std::fs::OpenOptions`].
///
/// Platform extensions (`custom_flags`, `mode`, `share_mode`) are not here:
/// code that needs them, for direct I/O say, keeps `std::fs::OpenOptions`
/// for that open and outage does not see the file.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct OpenOptions {
    read: bool,
    write: bool,
    append: bool,
    truncate: bool,
    create: bool,
    create_new: bool,
}

impl OpenOptions {
    /// Nothing set, as [`std::fs::OpenOptions::new`].
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Open for reading.
    pub fn read(&mut self, read: bool) -> &mut Self {
        self.read = read;
        self
    }

    /// Open for writing.
    pub fn write(&mut self, write: bool) -> &mut Self {
        self.write = write;
        self
    }

    /// Open for writing, every write going to the end of the file.
    pub fn append(&mut self, append: bool) -> &mut Self {
        self.append = append;
        self
    }

    /// Empty the file when it is opened.
    pub fn truncate(&mut self, truncate: bool) -> &mut Self {
        self.truncate = truncate;
        self
    }

    /// Make the file if it does not exist.
    pub fn create(&mut self, create: bool) -> &mut Self {
        self.create = create;
        self
    }

    /// Make the file, and fail if it exists.
    pub fn create_new(&mut self, create_new: bool) -> &mut Self {
        self.create_new = create_new;
        self
    }

    /// Opens `path` with these options.
    ///
    /// # Errors
    ///
    /// As [`std::fs::OpenOptions::open`]. On a simulated disk: the same
    /// kinds for a missing file, an existing one under `create_new`, a
    /// missing directory, or an invalid combination of options.
    pub fn open<P: AsRef<Path>>(&self, path: P) -> io::Result<File> {
        let path = path.as_ref();
        let Some((disk, parts)) = disk::find(path) else {
            let mut real = std::fs::OpenOptions::new();
            let _ = real
                .read(self.read)
                .write(self.write)
                .append(self.append)
                .truncate(self.truncate)
                .create(self.create)
                .create_new(self.create_new);
            return real.open(path).map(|f| File(Inner::Real(f)));
        };
        let write = self.write || self.append;
        if (self.create || self.create_new || self.truncate) && !write {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "outage: creating or truncating needs write or append access",
            ));
        }
        if !self.read && !write {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "outage: open needs read, write or append access",
            ));
        }
        let how = OpenHow {
            write,
            truncate: self.truncate && !self.create_new,
            create: self.create,
            create_new: self.create_new,
        };
        let (ino, is_dir) = disk.open(&parts, how)?;
        let name = if parts.is_empty() {
            ".".to_owned()
        } else {
            parts.join("/")
        };
        Ok(File(Inner::Sim(Sim {
            disk,
            ino,
            is_dir,
            pos: AtomicU64::new(0),
            read: self.read,
            write,
            append: self.append,
            name,
        })))
    }
}

// ----- metadata and directories ----------------------------------------------------

/// A file's or directory's length and kind.
#[derive(Debug, Clone)]
pub struct Metadata {
    is_dir: bool,
    len: u64,
}

impl Metadata {
    fn real(m: std::fs::Metadata) -> Self {
        Self {
            is_dir: m.is_dir(),
            len: m.len(),
        }
    }

    fn sim(is_dir: bool, len: u64) -> Self {
        Self { is_dir, len }
    }

    /// The length in bytes (zero for a directory on a simulated disk).
    #[must_use]
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether this is a directory.
    #[must_use]
    pub fn is_dir(&self) -> bool {
        self.is_dir
    }

    /// Whether this is a regular file.
    #[must_use]
    pub fn is_file(&self) -> bool {
        !self.is_dir
    }

    /// The kind, as a value with the same questions.
    #[must_use]
    pub fn file_type(&self) -> FileType {
        FileType {
            is_dir: self.is_dir,
        }
    }
}

/// Whether an entry is a file or a directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FileType {
    is_dir: bool,
}

impl FileType {
    /// Whether this is a directory.
    #[must_use]
    pub fn is_dir(&self) -> bool {
        self.is_dir
    }

    /// Whether this is a regular file.
    #[must_use]
    pub fn is_file(&self) -> bool {
        !self.is_dir
    }
}

/// The entries of a directory, from [`read_dir`].
#[derive(Debug)]
pub struct ReadDir(ReadDirInner);

#[derive(Debug)]
enum ReadDirInner {
    Real(Box<std::fs::ReadDir>),
    Sim(std::vec::IntoIter<DirEntry>),
}

impl Iterator for ReadDir {
    type Item = io::Result<DirEntry>;

    fn next(&mut self) -> Option<Self::Item> {
        match &mut self.0 {
            ReadDirInner::Real(it) => it.next().map(|entry| {
                let entry = entry?;
                let meta = entry.metadata()?;
                Ok(DirEntry {
                    path: entry.path(),
                    name: entry.file_name(),
                    meta: Metadata::real(meta),
                })
            }),
            ReadDirInner::Sim(it) => it.next().map(Ok),
        }
    }
}

/// One entry of a directory.
#[derive(Debug, Clone)]
pub struct DirEntry {
    path: PathBuf,
    name: OsString,
    meta: Metadata,
}

impl DirEntry {
    /// The entry's full path.
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    /// The entry's name within its directory.
    #[must_use]
    pub fn file_name(&self) -> OsString {
        self.name.clone()
    }

    /// The entry's length and kind, as they were when the directory was read.
    ///
    /// # Errors
    ///
    /// None today; the `Result` matches `std::fs::DirEntry::metadata`.
    pub fn metadata(&self) -> io::Result<Metadata> {
        Ok(self.meta.clone())
    }

    /// The entry's kind.
    ///
    /// # Errors
    ///
    /// None today; the `Result` matches `std::fs::DirEntry::file_type`.
    pub fn file_type(&self) -> io::Result<FileType> {
        Ok(self.meta.file_type())
    }
}

// ----- functions -------------------------------------------------------------------

/// The entries of a directory, as [`std::fs::read_dir`]. On a simulated disk
/// they come in name order.
///
/// # Errors
///
/// The path does not exist or is not a directory.
pub fn read_dir<P: AsRef<Path>>(path: P) -> io::Result<ReadDir> {
    let path = path.as_ref();
    match disk::find(path) {
        None => std::fs::read_dir(path).map(|it| ReadDir(ReadDirInner::Real(Box::new(it)))),
        Some((disk, parts)) => {
            let entries: Vec<DirEntry> = disk
                .list(&parts)?
                .into_iter()
                .map(|(name, is_dir, len)| DirEntry {
                    path: path.join(&name),
                    name: OsString::from(name),
                    meta: Metadata::sim(is_dir, len),
                })
                .collect();
            Ok(ReadDir(ReadDirInner::Sim(entries.into_iter())))
        }
    }
}

/// The length and kind of what `path` names, as [`std::fs::metadata`].
///
/// # Errors
///
/// The path does not exist.
pub fn metadata<P: AsRef<Path>>(path: P) -> io::Result<Metadata> {
    let path = path.as_ref();
    match disk::find(path) {
        None => std::fs::metadata(path).map(Metadata::real),
        Some((disk, parts)) => {
            let (is_dir, len) = disk.stat(&parts)?;
            Ok(Metadata::sim(is_dir, len))
        }
    }
}

/// Whether `path` names something, as [`std::fs::exists`]. Use this instead
/// of `Path::exists`, which never sees a simulated disk.
///
/// # Errors
///
/// The real file system could not tell (not a "does not exist" answer).
pub fn exists<P: AsRef<Path>>(path: P) -> io::Result<bool> {
    let path = path.as_ref();
    match disk::find(path) {
        None => path.try_exists(),
        Some((disk, parts)) => match disk.stat(&parts) {
            Ok(_) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        },
    }
}

/// Makes one directory, as [`std::fs::create_dir`].
///
/// # Errors
///
/// The parent does not exist, or the path is taken.
pub fn create_dir<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = path.as_ref();
    match disk::find(path) {
        None => std::fs::create_dir(path),
        Some((disk, parts)) => disk.mkdir(&parts, false),
    }
}

/// Makes a directory and every missing parent, as
/// [`std::fs::create_dir_all`].
///
/// # Errors
///
/// A component of the path is a file.
pub fn create_dir_all<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = path.as_ref();
    match disk::find(path) {
        None => std::fs::create_dir_all(path),
        Some((disk, parts)) => disk.mkdir(&parts, true),
    }
}

/// Removes a file, as [`std::fs::remove_file`].
///
/// # Errors
///
/// The file does not exist, or the path is a directory.
pub fn remove_file<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = path.as_ref();
    match disk::find(path) {
        None => std::fs::remove_file(path),
        Some((disk, parts)) => disk.remove(&parts, false),
    }
}

/// Removes an empty directory, as [`std::fs::remove_dir`].
///
/// # Errors
///
/// The directory does not exist, is not empty, or is a file.
pub fn remove_dir<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = path.as_ref();
    match disk::find(path) {
        None => std::fs::remove_dir(path),
        Some((disk, parts)) => disk.remove(&parts, true),
    }
}

/// Removes a directory and everything in it, as
/// [`std::fs::remove_dir_all`].
///
/// # Errors
///
/// The directory does not exist, or something in it cannot be removed.
pub fn remove_dir_all<P: AsRef<Path>>(path: P) -> io::Result<()> {
    let path = path.as_ref();
    if disk::find(path).is_none() {
        return std::fs::remove_dir_all(path);
    }
    for entry in read_dir(path)? {
        let entry = entry?;
        if entry.meta.is_dir() {
            remove_dir_all(entry.path())?;
        } else {
            remove_file(entry.path())?;
        }
    }
    remove_dir(path)
}

/// Renames a file or directory, replacing a file at the destination, as
/// [`std::fs::rename`].
///
/// # Errors
///
/// The source does not exist, or the destination cannot be replaced. One
/// path on a simulated disk and the other not, or on another disk, is
/// refused with [`io::ErrorKind::CrossesDevices`].
pub fn rename<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> io::Result<()> {
    let (from, to) = (from.as_ref(), to.as_ref());
    match (disk::find(from), disk::find(to)) {
        (None, None) => std::fs::rename(from, to),
        (Some((a, from)), Some((b, to))) if Arc::ptr_eq(&a, &b) => a.rename(&from, &to),
        _ => Err(io::Error::new(
            io::ErrorKind::CrossesDevices,
            "outage: rename between a simulated disk and another file system",
        )),
    }
}

/// Reads a whole file, as [`std::fs::read`].
///
/// # Errors
///
/// The file does not exist or cannot be read.
pub fn read<P: AsRef<Path>>(path: P) -> io::Result<Vec<u8>> {
    let mut out = Vec::new();
    let _ = File::open(path)?.read_to_end(&mut out)?;
    Ok(out)
}

/// Reads a whole file as text, as [`std::fs::read_to_string`].
///
/// # Errors
///
/// The file does not exist, cannot be read, or is not UTF-8.
pub fn read_to_string<P: AsRef<Path>>(path: P) -> io::Result<String> {
    let mut out = String::new();
    let _ = File::open(path)?.read_to_string(&mut out)?;
    Ok(out)
}

/// Writes a whole file, creating or emptying it first, as
/// [`std::fs::write`]. Nothing is synced.
///
/// # Errors
///
/// The directory does not exist or the file cannot be written.
pub fn write<P: AsRef<Path>, C: AsRef<[u8]>>(path: P, contents: C) -> io::Result<()> {
    File::create(path)?.write_all(contents.as_ref())
}

/// Copies a file's bytes to another path, as [`std::fs::copy`]; the number
/// of bytes copied. Nothing is synced.
///
/// # Errors
///
/// The source cannot be read or the destination cannot be written.
pub fn copy<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> io::Result<u64> {
    let (from, to) = (from.as_ref(), to.as_ref());
    if disk::find(from).is_none() && disk::find(to).is_none() {
        return std::fs::copy(from, to);
    }
    let bytes = read(from)?;
    write(to, &bytes)?;
    Ok(bytes.len() as u64)
}

#[cfg(test)]
mod tests {
    use std::io::{Read, Seek, SeekFrom, Write};

    use super::*;
    use crate::disk::{Mount, Tree, fresh_root};

    fn mounted() -> (Mount, PathBuf) {
        let root = fresh_root();
        (Mount::new(root.clone(), Tree::empty()), root)
    }

    #[test]
    fn test_fs_file_create_write_seek_read_on_a_simulated_disk() {
        let (_m, root) = mounted();
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(root.join("a"))
            .unwrap();
        f.write_all(b"hello world").unwrap();
        assert_eq!(f.seek(SeekFrom::Start(6)).unwrap(), 6);
        let mut s = String::new();
        let _ = f.read_to_string(&mut s).unwrap();
        assert_eq!(s, "world");
        assert_eq!(f.seek(SeekFrom::End(-5)).unwrap(), 6);
        assert_eq!(f.seek(SeekFrom::Current(-6)).unwrap(), 0);
        assert!(f.seek(SeekFrom::Current(-1)).is_err());
        assert_eq!(f.metadata().unwrap().len(), 11);
        f.set_len(5).unwrap();
        assert_eq!(read(root.join("a")).unwrap(), b"hello");
        f.sync_all().unwrap();
        f.sync_data().unwrap();
    }

    #[test]
    fn test_fs_append_writes_at_the_end_whatever_the_position() {
        let (_m, root) = mounted();
        write(root.join("log"), b"ab").unwrap();
        let mut f = OpenOptions::new()
            .append(true)
            .open(root.join("log"))
            .unwrap();
        f.write_all(b"cd").unwrap();
        let mut g = f.try_clone().unwrap();
        g.write_all(b"ef").unwrap();
        assert_eq!(read_to_string(root.join("log")).unwrap(), "abcdef");
    }

    #[test]
    fn test_fs_access_modes_are_enforced() {
        let (_m, root) = mounted();
        write(root.join("f"), b"x").unwrap();
        let mut r = File::open(root.join("f")).unwrap();
        assert_eq!(
            r.write(b"y").unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert_eq!(
            r.set_len(0).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        let mut w = OpenOptions::new().write(true).open(root.join("f")).unwrap();
        let mut buf = [0u8; 1];
        assert_eq!(
            w.read(&mut buf).unwrap_err().kind(),
            io::ErrorKind::PermissionDenied
        );
        assert!(OpenOptions::new().open(root.join("f")).is_err());
        assert!(
            OpenOptions::new()
                .read(true)
                .create(true)
                .open(root.join("g"))
                .is_err()
        );
    }

    #[test]
    fn test_fs_create_new_and_missing_paths() {
        let (_m, root) = mounted();
        let _ = File::create_new(root.join("n")).unwrap();
        assert_eq!(
            File::create_new(root.join("n")).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
        assert_eq!(
            File::open(root.join("missing")).unwrap_err().kind(),
            io::ErrorKind::NotFound
        );
        assert!(!exists(root.join("missing")).unwrap());
        assert!(exists(root.join("n")).unwrap());
        assert!(metadata(root.join("missing")).is_err());
    }

    #[test]
    fn test_fs_directories_rename_and_removal() {
        let (_m, root) = mounted();
        create_dir_all(root.join("d/e")).unwrap();
        assert!(create_dir(root.join("d")).is_err());
        create_dir(root.join("d/f")).unwrap();
        write(root.join("d/e/one"), b"1").unwrap();
        write(root.join("d/two"), b"22").unwrap();
        let names: Vec<(String, bool, u64)> = read_dir(root.join("d"))
            .unwrap()
            .map(|e| {
                let e = e.unwrap();
                let m = e.metadata().unwrap();
                assert_eq!(e.path(), root.join("d").join(e.file_name()));
                assert_eq!(e.file_type().unwrap().is_dir(), m.is_dir());
                (
                    e.file_name().to_string_lossy().into_owned(),
                    m.is_dir(),
                    m.len(),
                )
            })
            .collect();
        assert_eq!(
            names,
            [
                ("e".to_owned(), true, 0),
                ("f".to_owned(), true, 0),
                ("two".to_owned(), false, 2)
            ]
        );
        rename(root.join("d/two"), root.join("d/e/one")).unwrap();
        assert_eq!(read(root.join("d/e/one")).unwrap(), b"22");
        assert_eq!(copy(root.join("d/e/one"), root.join("copy")).unwrap(), 2);
        assert!(remove_dir(root.join("d")).is_err());
        assert!(remove_file(root.join("d")).is_err());
        remove_dir_all(root.join("d")).unwrap();
        assert!(!exists(root.join("d")).unwrap());
        assert!(metadata(&root).unwrap().is_dir());
    }

    #[test]
    fn test_fs_a_directory_opens_for_sync_on_a_simulated_disk() {
        let (m, root) = mounted();
        create_dir(root.join("d")).unwrap();
        let d = File::open(root.join("d")).unwrap();
        assert!(d.metadata().unwrap().is_dir());
        d.sync_all().unwrap();
        let mut buf = [0u8; 1];
        assert!((&d).read(&mut buf).is_err());
        assert!(OpenOptions::new().write(true).open(root.join("d")).is_err());
        let what: Vec<String> = m.0.take_events().into_iter().map(|e| e.what).collect();
        assert_eq!(what, ["mkdir d", "sync directory d"]);
    }

    #[test]
    fn test_fs_positioned_io_through_the_standard_traits() {
        #[cfg(unix)]
        use std::os::unix::fs::FileExt;
        #[cfg(windows)]
        use std::os::windows::fs::FileExt;

        let (_m, root) = mounted();
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(root.join("p"))
            .unwrap();
        let mut back = [0u8; 4];
        #[cfg(unix)]
        {
            assert_eq!(f.write_at(b"abcd", 4).unwrap(), 4);
            assert_eq!(f.read_at(&mut back, 4).unwrap(), 4);
        }
        #[cfg(windows)]
        {
            assert_eq!(f.seek_write(b"abcd", 4).unwrap(), 4);
            assert_eq!(f.seek_read(&mut back, 4).unwrap(), 4);
        }
        assert_eq!(&back, b"abcd");
        assert_eq!(f.metadata().unwrap().len(), 8);
    }

    #[test]
    fn test_fs_real_paths_pass_through_to_std() {
        let dir = std::env::temp_dir().join(format!("outage-fs-real-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        create_dir_all(dir.join("sub")).unwrap();
        write(dir.join("sub/a"), b"abc").unwrap();
        assert!(std::fs::metadata(dir.join("sub/a")).unwrap().is_file());
        let mut f = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join("sub/a"))
            .unwrap();
        let _ = f.seek(SeekFrom::End(0)).unwrap();
        f.write_all(b"d").unwrap();
        f.sync_all().unwrap();
        assert_eq!(f.metadata().unwrap().len(), 4);
        drop(f);
        rename(dir.join("sub/a"), dir.join("b")).unwrap();
        assert_eq!(read_to_string(dir.join("b")).unwrap(), "abcd");
        assert_eq!(read_dir(&dir).unwrap().count(), 2);
        assert!(exists(dir.join("b")).unwrap());
        remove_file(dir.join("b")).unwrap();
        remove_dir(dir.join("sub")).unwrap();
        remove_dir_all(&dir).unwrap();
        assert!(!exists(&dir).unwrap());
    }

    #[test]
    fn test_fs_rename_between_a_simulated_disk_and_a_real_path_is_refused() {
        let (_m, root) = mounted();
        write(root.join("a"), b"x").unwrap();
        let real = std::env::temp_dir().join("outage-fs-never-made");
        assert_eq!(
            rename(root.join("a"), &real).unwrap_err().kind(),
            io::ErrorKind::CrossesDevices
        );
    }
}
