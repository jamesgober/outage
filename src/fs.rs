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
//! - [`Metadata`] and [`FileType`] are this module's own types. They carry
//!   the length, the kind and, for a real path, the times.
//! - A simulated disk has no links and keeps no times, no permissions and
//!   no open flags. [`hard_link`] and the times of a [`Metadata`] answer
//!   [`io::ErrorKind::Unsupported`] there, and the platform's `OpenOptionsExt`
//!   settings are ignored.
//! - Permissions and locks are not here, and neither is `DirBuilder`. A
//!   call to `std::fs` for them does not find a path on a simulated disk
//!   (it is not on the real file system), so build those calls out of the
//!   crash tests with the same cfg that swaps the module.
//! - A handle opened for reading can be synced on a simulated disk. Windows
//!   refuses that on a real file.
//! - `write_at` (and `seek_write`) on a handle opened for appending writes
//!   at the offset it is given. Linux appends.
//! - `Path::exists`, `Path::is_dir` and `Path::metadata` call `std::fs`
//!   directly and never see a simulated disk. Use [`exists`] and
//!   [`metadata`].

use std::{
    ffi::OsString,
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::SystemTime,
};

use crate::disk::{self, Disk, Ino, OpenHow};

// ----- File ------------------------------------------------------------------------

/// A file, or on a simulated disk a directory opened to be synced.
///
/// Mirrors [`std::fs::File`]: [`Read`], [`Write`] and [`Seek`] for `File` and
/// `&File`, and positioned I/O through the standard extension traits
/// (`std::os::unix::fs::FileExt`, `std::os::windows::fs::FileExt`).
///
/// # Examples
///
/// ```
/// use std::io::{Read, Seek, Write};
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-file-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// let mut file = fs::File::create_new(dir.join("a"))?;
/// file.write_all(b"hello")?;
/// file.rewind()?;
/// let mut text = String::new();
/// file.read_to_string(&mut text)?;
/// assert_eq!(text, "hello");
/// drop(file);
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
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
    /// Shared with every clone of the handle, as the file position of a
    /// duplicated descriptor is. Held across a read or a write, so that
    /// two threads with clones of one handle do not start at one offset.
    pos: Arc<Mutex<u64>>,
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

    fn pos(&self) -> MutexGuard<'_, u64> {
        self.pos.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn read(&self, buf: &mut [u8]) -> io::Result<usize> {
        let mut pos = self.pos();
        let n = self.read_at(buf, *pos)?;
        *pos += n as u64;
        Ok(n)
    }

    fn write(&self, buf: &[u8]) -> io::Result<usize> {
        if !self.write {
            return Err(denied("writing"));
        }
        let mut pos = self.pos();
        let at = (!self.append).then_some(*pos);
        *pos = self.disk.write_at(self.ino, at, buf, &self.name)?;
        Ok(buf.len())
    }

    fn seek(&self, to: SeekFrom) -> io::Result<u64> {
        let mut pos = self.pos();
        let base = match to {
            SeekFrom::Start(n) => {
                *pos = n;
                return Ok(n);
            }
            SeekFrom::End(_) => self.disk.len(self.ino)?,
            SeekFrom::Current(_) => *pos,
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
        *pos = target;
        Ok(target)
    }
}

impl File {
    /// Opens a file for reading, as [`std::fs::File::open`].
    ///
    /// # Examples
    ///
    /// ```
    /// use std::io::Read;
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-file-open-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// let mut text = String::new();
    /// fs::File::open(dir.join("a"))?.read_to_string(&mut text)?;
    /// assert_eq!(text, "hello");
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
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
    /// # Examples
    ///
    /// ```
    /// use std::io::Write;
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-file-create-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// let mut file = fs::File::create(dir.join("a"))?;
    /// file.write_all(b"hello")?;
    /// assert_eq!(fs::read(dir.join("a"))?, b"hello");
    /// # drop(file);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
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
    /// # Examples
    ///
    /// ```
    /// use std::io::ErrorKind;
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-file-create-new-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::File::create_new(dir.join("a"))?;
    /// // The path is taken now.
    /// let again = fs::File::create_new(dir.join("a"));
    /// assert_eq!(again.unwrap_err().kind(), ErrorKind::AlreadyExists);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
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
    ///
    /// # Examples
    ///
    /// ```
    /// use std::io::Write;
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-file-options-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// let mut log = fs::File::options()
    ///     .append(true)
    ///     .create(true)
    ///     .open(dir.join("log"))?;
    /// log.write_all(b"hello")?;
    /// assert_eq!(fs::read(dir.join("log"))?, b"hello");
    /// # drop(log);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn options() -> OpenOptions {
        OpenOptions::new()
    }

    /// Makes the file's bytes and length durable. On a simulated disk a
    /// directory handle makes that directory's names durable.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::io::Write;
    /// use outage::fs;
    ///
    /// // A new file survives a power cut once its bytes and its name are synced.
    /// outage::check(
    ///     |dir, acks| {
    ///         let mut file = fs::File::create(dir.join("a"))?;
    ///         file.write_all(b"hello")?;
    ///         file.sync_all()?;
    ///         fs::File::open(dir)?.sync_all()?;
    ///         acks.push(());
    ///         std::io::Result::Ok(())
    ///     },
    ///     |dir, _acked: &[()]| match fs::read(dir.join("a")) {
    ///         Ok(bytes) if bytes == b"hello" => Ok(()),
    ///         other => Err(format!("a is {other:?}")),
    ///     },
    /// )
    /// .unwrap();
    /// ```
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
    /// # Examples
    ///
    /// ```
    /// use std::io::Write;
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-file-sync-data-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// let mut file = fs::File::create(dir.join("a"))?;
    /// file.write_all(b"hello")?;
    /// file.sync_data()?;
    /// # drop(file);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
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
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-file-set-len-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// let file = fs::File::create(dir.join("a"))?;
    /// file.set_len(4)?;
    /// assert_eq!(fs::read(dir.join("a"))?, [0u8; 4]);
    /// # drop(file);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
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

    /// Sets the file's modified time, as [`std::fs::File::set_modified`]. A
    /// simulated disk keeps no times: there the call succeeds and nothing is
    /// recorded.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::time::{Duration, SystemTime};
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-file-set-modified-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// let file = fs::File::create(dir.join("a"))?;
    /// let then = SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000);
    /// file.set_modified(then)?;
    /// assert_eq!(file.metadata()?.modified()?, then);
    /// # drop(file);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// The real file system's error.
    pub fn set_modified(&self, time: SystemTime) -> io::Result<()> {
        match &self.0 {
            Inner::Real(f) => f.set_modified(time),
            Inner::Sim(_) => Ok(()),
        }
    }

    /// The file's length and kind.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-file-metadata-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// let meta = fs::File::open(dir.join("a"))?.metadata()?;
    /// assert!(meta.is_file());
    /// assert_eq!(meta.len(), 5);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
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

    /// A second handle to the same file. The two share one position, as the
    /// handles `std` gives do: a read through one moves the other.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::io::Write;
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-file-try-clone-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// let file = fs::File::create(dir.join("a"))?;
    /// let mut second = file.try_clone()?;
    /// second.write_all(b"hello")?;
    /// assert_eq!(file.metadata()?.len(), 5);
    /// # drop((file, second));
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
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
                pos: Arc::clone(&s.pos),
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
/// The platform's extension trait is here too
/// (`std::os::unix::fs::OpenOptionsExt`,
/// `std::os::windows::fs::OpenOptionsExt`). Its settings go to the real file
/// system unchanged. A simulated disk keeps no permissions and has no flags,
/// so there they are ignored: a file opened for direct I/O, say, is served
/// like any other.
///
/// # Examples
///
/// ```
/// use std::io::Write;
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-open-options-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// // What `File::create` does, spelled out.
/// let mut file = fs::OpenOptions::new()
///     .write(true)
///     .create(true)
///     .truncate(true)
///     .open(dir.join("a"))?;
/// file.write_all(b"hello")?;
/// assert_eq!(fs::read(dir.join("a"))?, b"hello");
/// drop(file);
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_excessive_bools)]
pub struct OpenOptions {
    read: bool,
    write: bool,
    append: bool,
    truncate: bool,
    create: bool,
    create_new: bool,
    platform: Platform,
}

/// The platform's own open settings, kept as given. A real open hands them
/// to `std::fs::OpenOptions`; a simulated disk ignores them.
#[cfg(unix)]
#[derive(Debug, Clone, Copy, Default)]
struct Platform {
    mode: Option<u32>,
    custom_flags: Option<i32>,
}

#[cfg(unix)]
impl Platform {
    fn apply(self, real: &mut std::fs::OpenOptions) {
        use std::os::unix::fs::OpenOptionsExt as _;

        if let Some(mode) = self.mode {
            let _ = real.mode(mode);
        }
        if let Some(flags) = self.custom_flags {
            let _ = real.custom_flags(flags);
        }
    }
}

/// The platform's own open settings, kept as given. A real open hands them
/// to `std::fs::OpenOptions`; a simulated disk ignores them.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, Default)]
struct Platform {
    access_mode: Option<u32>,
    share_mode: Option<u32>,
    custom_flags: Option<u32>,
    attributes: Option<u32>,
    security_qos_flags: Option<u32>,
}

#[cfg(windows)]
impl Platform {
    fn apply(self, real: &mut std::fs::OpenOptions) {
        use std::os::windows::fs::OpenOptionsExt as _;

        if let Some(access) = self.access_mode {
            let _ = real.access_mode(access);
        }
        if let Some(share) = self.share_mode {
            let _ = real.share_mode(share);
        }
        if let Some(flags) = self.custom_flags {
            let _ = real.custom_flags(flags);
        }
        if let Some(attributes) = self.attributes {
            let _ = real.attributes(attributes);
        }
        if let Some(flags) = self.security_qos_flags {
            let _ = real.security_qos_flags(flags);
        }
    }
}

/// No open settings of its own on this platform.
#[cfg(not(any(unix, windows)))]
#[derive(Debug, Clone, Copy, Default)]
struct Platform;

#[cfg(not(any(unix, windows)))]
impl Platform {
    fn apply(self, _real: &mut std::fs::OpenOptions) {}
}

impl OpenOptions {
    /// Nothing set, as [`std::fs::OpenOptions::new`].
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-open-options-new-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// let mut options = fs::OpenOptions::new();
    /// // With nothing set there is no way to open a file.
    /// assert!(options.open(dir.join("a")).is_err());
    /// options.write(true).create(true);
    /// options.open(dir.join("a"))?;
    /// assert!(fs::exists(dir.join("a"))?);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Open for reading.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::io::Read;
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-open-options-read-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// let mut file = fs::OpenOptions::new().read(true).open(dir.join("a"))?;
    /// let mut text = String::new();
    /// file.read_to_string(&mut text)?;
    /// assert_eq!(text, "hello");
    /// # drop(file);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn read(&mut self, read: bool) -> &mut Self {
        self.read = read;
        self
    }

    /// Open for writing.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::io::Write;
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-open-options-write-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// // The file keeps its bytes; the write starts at the front.
    /// let mut file = fs::OpenOptions::new().write(true).open(dir.join("a"))?;
    /// file.write_all(b"J")?;
    /// assert_eq!(fs::read(dir.join("a"))?, b"Jello");
    /// # drop(file);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn write(&mut self, write: bool) -> &mut Self {
        self.write = write;
        self
    }

    /// Open for writing, every write going to the end of the file.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::io::Write;
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-open-options-append-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("log"), b"ab")?;
    /// let mut log = fs::OpenOptions::new().append(true).open(dir.join("log"))?;
    /// log.write_all(b"cd")?;
    /// assert_eq!(fs::read(dir.join("log"))?, b"abcd");
    /// # drop(log);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn append(&mut self, append: bool) -> &mut Self {
        self.append = append;
        self
    }

    /// Empty the file when it is opened.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-open-options-truncate-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// let file = fs::OpenOptions::new()
    ///     .write(true)
    ///     .truncate(true)
    ///     .open(dir.join("a"))?;
    /// assert_eq!(file.metadata()?.len(), 0);
    /// # drop(file);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn truncate(&mut self, truncate: bool) -> &mut Self {
        self.truncate = truncate;
        self
    }

    /// Make the file if it does not exist.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-open-options-create-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// assert!(!fs::exists(dir.join("a"))?);
    /// fs::OpenOptions::new()
    ///     .write(true)
    ///     .create(true)
    ///     .open(dir.join("a"))?;
    /// assert!(fs::exists(dir.join("a"))?);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn create(&mut self, create: bool) -> &mut Self {
        self.create = create;
        self
    }

    /// Make the file, and fail if it exists.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::io::ErrorKind;
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-open-options-create-new-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// let mut options = fs::OpenOptions::new();
    /// options.write(true).create_new(true);
    /// options.open(dir.join("a"))?;
    /// let again = options.open(dir.join("a"));
    /// assert_eq!(again.unwrap_err().kind(), ErrorKind::AlreadyExists);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    pub fn create_new(&mut self, create_new: bool) -> &mut Self {
        self.create_new = create_new;
        self
    }

    /// Opens `path` with these options.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::io::ErrorKind;
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-open-options-open-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// let mut options = fs::OpenOptions::new();
    /// options.read(true);
    /// assert_eq!(options.open(dir.join("a"))?.metadata()?.len(), 5);
    /// // The same options open any number of files.
    /// let missing = options.open(dir.join("missing"));
    /// assert_eq!(missing.unwrap_err().kind(), ErrorKind::NotFound);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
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
            self.platform.apply(&mut real);
            return real.open(path).map(|f| File(Inner::Real(f)));
        };
        let write = self.write || self.append;
        if (self.create || self.create_new || self.truncate) && !write {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "outage: creating or truncating needs write or append access",
            ));
        }
        // As `std`: `create_new` makes the file, so there is nothing to empty
        // and `truncate` is not looked at.
        if self.append && self.truncate && !self.create_new {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "outage: a file cannot be opened to append and be truncated",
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
            pos: Arc::new(Mutex::new(0)),
            read: self.read,
            write,
            append: self.append,
            name,
        })))
    }
}

/// The Unix open settings, as on [`std::fs::OpenOptions`]. A real path gets
/// them unchanged. A simulated disk keeps no permissions and has no flags,
/// so there they are ignored.
///
/// # Examples
///
/// ```
/// use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
/// use outage::fs;
///
/// let dir = std::env::temp_dir()
///     .join(format!("outage-doc-open-options-ext-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::OpenOptions::new()
///     .write(true)
///     .create_new(true)
///     .mode(0o600)
///     .open(dir.join("a"))?;
/// // Nobody but the owner can read the new file.
/// let mode = std::fs::metadata(dir.join("a"))?.permissions().mode();
/// assert_eq!(mode & 0o077, 0);
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
#[cfg(unix)]
impl std::os::unix::fs::OpenOptionsExt for OpenOptions {
    fn mode(&mut self, mode: u32) -> &mut Self {
        self.platform.mode = Some(mode);
        self
    }

    fn custom_flags(&mut self, flags: i32) -> &mut Self {
        self.platform.custom_flags = Some(flags);
        self
    }
}

/// The Windows open settings, as on [`std::fs::OpenOptions`]. A real path
/// gets them unchanged. A simulated disk keeps no permissions and has no
/// flags, so there they are ignored.
///
/// # Examples
///
/// ```
/// use std::os::windows::fs::OpenOptionsExt;
/// use outage::fs;
///
/// let dir = std::env::temp_dir()
///     .join(format!("outage-doc-open-options-ext-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// // Share mode zero: nothing else opens the file while this handle lives.
/// let file = fs::OpenOptions::new()
///     .write(true)
///     .create_new(true)
///     .share_mode(0)
///     .open(dir.join("a"))?;
/// assert!(fs::File::open(dir.join("a")).is_err());
/// drop(file);
/// assert!(fs::File::open(dir.join("a")).is_ok());
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
#[cfg(windows)]
impl std::os::windows::fs::OpenOptionsExt for OpenOptions {
    fn access_mode(&mut self, access: u32) -> &mut Self {
        self.platform.access_mode = Some(access);
        self
    }

    fn share_mode(&mut self, val: u32) -> &mut Self {
        self.platform.share_mode = Some(val);
        self
    }

    fn custom_flags(&mut self, flags: u32) -> &mut Self {
        self.platform.custom_flags = Some(flags);
        self
    }

    fn attributes(&mut self, val: u32) -> &mut Self {
        self.platform.attributes = Some(val);
        self
    }

    fn security_qos_flags(&mut self, flags: u32) -> &mut Self {
        self.platform.security_qos_flags = Some(flags);
        self
    }
}

// ----- metadata and directories ----------------------------------------------------

/// A file's or directory's length and kind and, for a real path, its times.
///
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-metadata-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::write(dir.join("a"), b"hello")?;
/// let meta: fs::Metadata = fs::metadata(dir.join("a"))?;
/// assert!(meta.is_file());
/// assert_eq!(meta.len(), 5);
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct Metadata {
    is_dir: bool,
    is_file: bool,
    is_symlink: bool,
    len: u64,
    /// `None` on a simulated disk, which keeps no times.
    times: Option<Times>,
}

/// A real file's times as the platform gave them; `None` for one it has not.
#[derive(Debug, Clone, Copy)]
struct Times {
    modified: Option<SystemTime>,
    accessed: Option<SystemTime>,
    created: Option<SystemTime>,
}

impl Metadata {
    fn real(m: std::fs::Metadata) -> Self {
        Self {
            is_dir: m.is_dir(),
            is_file: m.is_file(),
            is_symlink: m.is_symlink(),
            len: m.len(),
            times: Some(Times {
                modified: m.modified().ok(),
                accessed: m.accessed().ok(),
                created: m.created().ok(),
            }),
        }
    }

    /// The simulated disk holds files and directories, nothing else.
    fn sim(is_dir: bool, len: u64) -> Self {
        Self {
            is_dir,
            is_file: !is_dir,
            is_symlink: false,
            len,
            times: None,
        }
    }

    /// One of the times, picked by `of`; `what` names it in the error.
    fn time(&self, what: &str, of: fn(&Times) -> Option<SystemTime>) -> io::Result<SystemTime> {
        let Some(times) = &self.times else {
            return Err(io::Error::new(
                io::ErrorKind::Unsupported,
                "outage: a simulated disk keeps no times",
            ));
        };
        of(times).ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::Unsupported,
                format!("outage: this platform gave no {what} time"),
            )
        })
    }

    /// The length in bytes (zero for a directory on a simulated disk).
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-metadata-len-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// assert_eq!(fs::metadata(dir.join("a"))?.len(), 5);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    #[allow(clippy::len_without_is_empty)]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether this is a directory.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-metadata-is-dir-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// assert!(fs::metadata(&dir)?.is_dir());
    /// assert!(!fs::metadata(dir.join("a"))?.is_dir());
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn is_dir(&self) -> bool {
        self.is_dir
    }

    /// Whether this is a regular file.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-metadata-is-file-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// assert!(fs::metadata(dir.join("a"))?.is_file());
    /// assert!(!fs::metadata(&dir)?.is_file());
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn is_file(&self) -> bool {
        self.is_file
    }

    /// The kind, as a value with the same questions.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-metadata-file-type-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// let meta = fs::metadata(&dir)?;
    /// assert_eq!(meta.file_type().is_dir(), meta.is_dir());
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn file_type(&self) -> FileType {
        FileType {
            is_dir: self.is_dir,
            is_file: self.is_file,
            is_symlink: self.is_symlink,
        }
    }

    /// Whether this is a symbolic link, as [`std::fs::Metadata::is_symlink`].
    /// Only [`symlink_metadata`] and a directory entry can say yes; nothing
    /// on a simulated disk is a link.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-metadata-is-symlink-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// assert!(!fs::symlink_metadata(dir.join("a"))?.is_symlink());
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn is_symlink(&self) -> bool {
        self.is_symlink
    }

    /// When the file was last changed, as [`std::fs::Metadata::modified`].
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-metadata-modified-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// let modified = fs::metadata(dir.join("a"))?.modified()?;
    /// assert_eq!(modified, std::fs::metadata(dir.join("a"))?.modified()?);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::Unsupported`] on a simulated disk, which keeps no
    /// times, and where the platform has no such time.
    pub fn modified(&self) -> io::Result<SystemTime> {
        self.time("modified", |t| t.modified)
    }

    /// When the file was last read, as [`std::fs::Metadata::accessed`].
    ///
    /// # Examples
    ///
    /// ```
    /// use std::time::SystemTime;
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-metadata-accessed-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// let accessed = fs::metadata(dir.join("a"))?.accessed()?;
    /// assert!(accessed > SystemTime::UNIX_EPOCH);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::Unsupported`] on a simulated disk, which keeps no
    /// times, and where the platform has no such time.
    pub fn accessed(&self) -> io::Result<SystemTime> {
        self.time("accessed", |t| t.accessed)
    }

    /// When the file was made, as [`std::fs::Metadata::created`].
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-metadata-created-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// // Not every platform and file system keeps this time.
    /// let created = fs::metadata(dir.join("a"))?.created().ok();
    /// assert_eq!(created, std::fs::metadata(dir.join("a"))?.created().ok());
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// [`io::ErrorKind::Unsupported`] on a simulated disk, which keeps no
    /// times, and where the platform or the file system has no such time.
    pub fn created(&self) -> io::Result<SystemTime> {
        self.time("created", |t| t.created)
    }
}

/// Whether an entry is a file or a directory.
///
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-file-type-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::write(dir.join("a"), b"hello")?;
/// let kind: fs::FileType = fs::metadata(dir.join("a"))?.file_type();
/// assert!(kind.is_file());
/// assert_ne!(kind, fs::metadata(&dir)?.file_type());
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct FileType {
    is_dir: bool,
    is_file: bool,
    is_symlink: bool,
}

impl FileType {
    /// Whether this is a directory.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-file-type-is-dir-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// assert!(fs::metadata(&dir)?.file_type().is_dir());
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn is_dir(&self) -> bool {
        self.is_dir
    }

    /// Whether this is a regular file.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-file-type-is-file-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// assert!(fs::metadata(dir.join("a"))?.file_type().is_file());
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn is_file(&self) -> bool {
        self.is_file
    }

    /// Whether this is a symbolic link, as [`std::fs::FileType::is_symlink`].
    /// Nothing on a simulated disk is a link.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-file-type-is-symlink-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// let entry = fs::read_dir(&dir)?.next().expect("one entry")?;
    /// assert!(!entry.file_type()?.is_symlink());
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn is_symlink(&self) -> bool {
        self.is_symlink
    }
}

/// The entries of a directory, from [`read_dir`].
///
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-read-dir-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::write(dir.join("a"), b"hello")?;
/// let entries: fs::ReadDir = fs::read_dir(&dir)?;
/// let mut names = Vec::new();
/// for entry in entries {
///     names.push(entry?.file_name());
/// }
/// assert_eq!(names, ["a"]);
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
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
///
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-dir-entry-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::write(dir.join("a"), b"hello")?;
/// let entry: fs::DirEntry = fs::read_dir(&dir)?.next().expect("one entry")?;
/// assert_eq!(entry.file_name(), "a");
/// assert_eq!(entry.metadata()?.len(), 5);
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug, Clone)]
pub struct DirEntry {
    path: PathBuf,
    name: OsString,
    meta: Metadata,
}

impl DirEntry {
    /// The entry's full path.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-dir-entry-path-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// let entry = fs::read_dir(&dir)?.next().expect("one entry")?;
    /// assert_eq!(entry.path(), dir.join("a"));
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn path(&self) -> PathBuf {
        self.path.clone()
    }

    /// The entry's name within its directory.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-dir-entry-file-name-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// let entry = fs::read_dir(&dir)?.next().expect("one entry")?;
    /// assert_eq!(entry.file_name(), "a");
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn file_name(&self) -> OsString {
        self.name.clone()
    }

    /// The entry's length and kind, as they were when the directory was read.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-dir-entry-metadata-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// let entry = fs::read_dir(&dir)?.next().expect("one entry")?;
    /// assert_eq!(entry.metadata()?.len(), 5);
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// None today; the `Result` matches `std::fs::DirEntry::metadata`.
    pub fn metadata(&self) -> io::Result<Metadata> {
        Ok(self.meta.clone())
    }

    /// The entry's kind.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::fs;
    ///
    /// # let dir = std::env::temp_dir()
    /// #     .join(format!("outage-doc-dir-entry-file-type-{}", std::process::id()));
    /// # fs::create_dir_all(&dir)?;
    /// fs::write(dir.join("a"), b"hello")?;
    /// let entry = fs::read_dir(&dir)?.next().expect("one entry")?;
    /// assert!(entry.file_type()?.is_file());
    /// # fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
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
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-fs-read-dir-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::write(dir.join("b"), b"22")?;
/// fs::write(dir.join("a"), b"1")?;
/// let mut names = Vec::new();
/// for entry in fs::read_dir(&dir)? {
///     names.push(entry?.file_name());
/// }
/// // A real directory lists in no fixed order.
/// names.sort();
/// assert_eq!(names, ["a", "b"]);
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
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
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-fs-metadata-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::write(dir.join("a"), b"hello")?;
/// assert_eq!(fs::metadata(dir.join("a"))?.len(), 5);
/// assert!(fs::metadata(&dir)?.is_dir());
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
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

/// As [`metadata`], but a symbolic link is described itself and not
/// followed, as [`std::fs::symlink_metadata`]. A simulated disk has no
/// links, so there the two are the same.
///
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir()
///     .join(format!("outage-doc-fs-symlink-metadata-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::write(dir.join("a"), b"hello")?;
/// let meta = fs::symlink_metadata(dir.join("a"))?;
/// assert!(meta.is_file());
/// assert!(!meta.is_symlink());
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// The path does not exist.
pub fn symlink_metadata<P: AsRef<Path>>(path: P) -> io::Result<Metadata> {
    let path = path.as_ref();
    match disk::find(path) {
        None => std::fs::symlink_metadata(path).map(Metadata::real),
        Some(_) => metadata(path),
    }
}

/// Whether `path` names something, as [`std::fs::exists`]. Use this instead
/// of `Path::exists`, which never sees a simulated disk.
///
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-fs-exists-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// assert!(fs::exists(&dir)?);
/// assert!(!fs::exists(dir.join("missing"))?);
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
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

/// The absolute path of what `path` names, with `.`, `..` and links
/// resolved, as [`std::fs::canonicalize`]. A simulated disk has no links:
/// there the answer is the path below the disk's directory with `.` and
/// `..` resolved, and it is still a path on that disk.
///
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir()
///     .join(format!("outage-doc-fs-canonicalize-{}", std::process::id()));
/// fs::create_dir_all(dir.join("sub"))?;
/// fs::write(dir.join("a"), b"hello")?;
/// let plain = fs::canonicalize(dir.join("a"))?;
/// assert!(plain.is_absolute());
/// assert_eq!(fs::canonicalize(dir.join("sub").join("..").join("a"))?, plain);
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// The path does not exist.
pub fn canonicalize<P: AsRef<Path>>(path: P) -> io::Result<PathBuf> {
    let path = path.as_ref();
    match disk::find(path) {
        None => std::fs::canonicalize(path),
        Some((disk, parts)) => {
            let _ = disk.stat(&parts)?;
            let mut resolved = disk.root.clone();
            resolved.extend(&parts);
            Ok(resolved)
        }
    }
}

/// Makes one directory, as [`std::fs::create_dir`].
///
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-fs-create-dir-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::create_dir(dir.join("sub"))?;
/// assert!(fs::metadata(dir.join("sub"))?.is_dir());
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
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
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir()
///     .join(format!("outage-doc-fs-create-dir-all-{}", std::process::id()));
/// fs::create_dir_all(dir.join("a").join("b"))?;
/// assert!(fs::metadata(dir.join("a").join("b"))?.is_dir());
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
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
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir()
///     .join(format!("outage-doc-fs-remove-file-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::write(dir.join("a"), b"hello")?;
/// fs::remove_file(dir.join("a"))?;
/// assert!(!fs::exists(dir.join("a"))?);
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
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
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-fs-remove-dir-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::create_dir(dir.join("sub"))?;
/// fs::remove_dir(dir.join("sub"))?;
/// assert!(!fs::exists(dir.join("sub"))?);
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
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
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir()
///     .join(format!("outage-doc-fs-remove-dir-all-{}", std::process::id()));
/// fs::create_dir_all(dir.join("sub"))?;
/// fs::write(dir.join("sub").join("a"), b"hello")?;
/// fs::remove_dir_all(&dir)?;
/// assert!(!fs::exists(&dir)?);
/// # Ok::<(), std::io::Error>(())
/// ```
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
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-fs-rename-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::write(dir.join("a.tmp"), b"hello")?;
/// fs::rename(dir.join("a.tmp"), dir.join("a"))?;
/// assert!(!fs::exists(dir.join("a.tmp"))?);
/// assert_eq!(fs::read(dir.join("a"))?, b"hello");
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// The source does not exist, or the destination cannot be replaced. One
/// path on a simulated disk and the other not, or on another disk, is
/// refused with [`io::ErrorKind::CrossesDevices`].
pub fn rename<P: AsRef<Path>, Q: AsRef<Path>>(from: P, to: Q) -> io::Result<()> {
    let (from, to) = (from.as_ref(), to.as_ref());
    // A name with a NUL byte is on no disk, so with one such path and one
    // on a simulated disk the answer would be that they are on two
    // devices. `std` says what is wrong with the name.
    if [from, to]
        .iter()
        .any(|path| path.as_os_str().as_encoded_bytes().contains(&0))
    {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "file name contained an unexpected NUL byte",
        ));
    }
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
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-fs-read-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::write(dir.join("a"), b"hello")?;
/// assert_eq!(fs::read(dir.join("a"))?, b"hello");
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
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
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir()
///     .join(format!("outage-doc-fs-read-to-string-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::write(dir.join("a"), "hello")?;
/// assert_eq!(fs::read_to_string(dir.join("a"))?, "hello");
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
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
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-fs-write-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::write(dir.join("a"), b"first")?;
/// // A second write replaces the first.
/// fs::write(dir.join("a"), b"hello")?;
/// assert_eq!(fs::read(dir.join("a"))?, b"hello");
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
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
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-fs-copy-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::write(dir.join("a"), b"hello")?;
/// assert_eq!(fs::copy(dir.join("a"), dir.join("b"))?, 5);
/// assert_eq!(fs::read(dir.join("b"))?, b"hello");
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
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

/// Gives a file a second name, as [`std::fs::hard_link`]. A simulated disk
/// has no hard links and refuses.
///
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-fs-hard-link-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::write(dir.join("a"), b"hello")?;
/// fs::hard_link(dir.join("a"), dir.join("b"))?;
/// assert_eq!(fs::read(dir.join("b"))?, b"hello");
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// The original does not exist, or the new name is taken. With either path
/// on a simulated disk, [`io::ErrorKind::Unsupported`].
pub fn hard_link<P: AsRef<Path>, Q: AsRef<Path>>(original: P, link: Q) -> io::Result<()> {
    let (original, link) = (original.as_ref(), link.as_ref());
    if disk::find(original).is_none() && disk::find(link).is_none() {
        return std::fs::hard_link(original, link);
    }
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "outage: a simulated disk has no hard links",
    ))
}

/// Where a symbolic link points, as [`std::fs::read_link`]. Nothing on a
/// simulated disk is a link, so there the call fails for every path.
///
/// # Examples
///
/// ```
/// use outage::fs;
///
/// let dir = std::env::temp_dir().join(format!("outage-doc-fs-read-link-{}", std::process::id()));
/// fs::create_dir_all(&dir)?;
/// fs::write(dir.join("a"), b"hello")?;
/// // A plain file is not a link.
/// assert!(fs::read_link(dir.join("a")).is_err());
/// fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
///
/// # Errors
///
/// The path does not exist, or is not a link. On a simulated disk that is
/// [`io::ErrorKind::NotFound`] for a missing path and
/// [`io::ErrorKind::InvalidInput`] for any other.
pub fn read_link<P: AsRef<Path>>(path: P) -> io::Result<PathBuf> {
    let path = path.as_ref();
    match disk::find(path) {
        None => std::fs::read_link(path),
        Some((disk, parts)) => {
            let _ = disk.stat(&parts)?;
            Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "outage: not a link; a simulated disk has none",
            ))
        }
    }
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
