//! A reader for the log a `dm-log-writes` target keeps.
//!
//! The format (`Documentation/admin-guide/device-mapper/log-writes.rst`): a
//! super block in sector 0, then each entry as one header sector followed,
//! for a write, by its data.

use std::{
    fs::File,
    io::{self, Read, Seek, SeekFrom, Write},
    path::Path,
};

const MAGIC: u64 = 0x006a_7366_7773_6872;
const FLUSH: u64 = 1 << 0;
const FUA: u64 = 1 << 1;
const DISCARD: u64 = 1 << 2;
const MARK: u64 = 1 << 3;

/// One logged event, in the order the device completed it.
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
/// #     .join(format!("outage-doc-entry-{}", std::process::id()));
/// # std::fs::create_dir_all(&dir)?;
/// # let path = dir.join("log");
/// # std::fs::write(&path, log_image(&[(0, 0, 8, "a0"), (3, 2, 0, ""), (0, 0, 1, "")]))?;
/// use outage::kernel::Log;
///
/// // The log holds the mark `a0`, a write of two sectors at sector 3 and a
/// // flush.
/// let log = Log::open(&path)?;
/// let [mark, write, flush] = log.entries() else {
///     panic!("the log has three entries");
/// };
/// assert_eq!(mark.mark(), Some("a0"));
/// assert_eq!((write.offset(), write.len()), (3 * 512, 2 * 512));
/// assert!(flush.is_flush());
/// # drop(log);
/// # std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    flags: u64,
    at: u64,
    len: u64,
    data: u64,
    mark: Option<String>,
}

impl Entry {
    /// The first byte on the device a write or discard covers.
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
    /// #     .join(format!("outage-doc-entry-offset-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(3, 2, 0, "")]))?;
    /// use outage::kernel::Log;
    ///
    /// // The log holds one write: two sectors at sector 3.
    /// let log = Log::open(&path)?;
    /// assert_eq!(log.entries()[0].offset(), 3 * 512);
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn offset(&self) -> u64 {
        self.at
    }

    /// The length in bytes of a write or discard; zero for a bare flush or
    /// a mark.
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
    /// #     .join(format!("outage-doc-entry-len-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(3, 2, 0, ""), (0, 0, 1, "")]))?;
    /// use outage::kernel::Log;
    ///
    /// // The log holds a write of two sectors and a flush.
    /// let log = Log::open(&path)?;
    /// assert_eq!(log.entries()[0].len(), 2 * 512);
    /// assert_eq!(log.entries()[1].len(), 0);
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn len(&self) -> u64 {
        self.len
    }

    /// Whether the entry covers no bytes.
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
    /// #     .join(format!("outage-doc-entry-is-empty-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(3, 2, 0, ""), (0, 0, 1, "")]))?;
    /// use outage::kernel::Log;
    ///
    /// // The log holds a write of two sectors and a flush.
    /// let log = Log::open(&path)?;
    /// assert!(!log.entries()[0].is_empty());
    /// assert!(log.entries()[1].is_empty());
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Whether the entry is, or carries, a cache flush.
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
    /// #     .join(format!("outage-doc-entry-is-flush-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(3, 2, 0, ""), (0, 0, 1, "")]))?;
    /// use outage::kernel::Log;
    ///
    /// // The log holds a write and the flush after it.
    /// let log = Log::open(&path)?;
    /// assert!(!log.entries()[0].is_flush());
    /// assert!(log.entries()[1].is_flush());
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn is_flush(&self) -> bool {
        self.flags & FLUSH != 0
    }

    /// Whether the write was forced to the media when it completed (FUA).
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
    /// #     .join(format!("outage-doc-entry-is-fua-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(9, 1, 2, ""), (3, 2, 0, "")]))?;
    /// use outage::kernel::Log;
    ///
    /// // The log holds a FUA write and a write without the flag.
    /// let log = Log::open(&path)?;
    /// assert!(log.entries()[0].is_fua());
    /// assert!(!log.entries()[1].is_fua());
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn is_fua(&self) -> bool {
        self.flags & FUA != 0
    }

    /// Whether the entry discards its range.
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
    /// #     .join(format!("outage-doc-entry-is-discard-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(3, 1, 4, ""), (3, 2, 0, "")]))?;
    /// use outage::kernel::Log;
    ///
    /// // The log holds a discard of one sector and a write.
    /// let log = Log::open(&path)?;
    /// assert!(log.entries()[0].is_discard());
    /// assert!(!log.entries()[1].is_discard());
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn is_discard(&self) -> bool {
        self.flags & DISCARD != 0
    }

    /// The label of a mark entry.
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
    /// #     .join(format!("outage-doc-entry-mark-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(0, 0, 8, "a0"), (0, 0, 1, "")]))?;
    /// use outage::kernel::Log;
    ///
    /// // The log holds the mark `a0` and a flush.
    /// let log = Log::open(&path)?;
    /// assert_eq!(log.entries()[0].mark(), Some("a0"));
    /// assert_eq!(log.entries()[1].mark(), None);
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn mark(&self) -> Option<&str> {
        self.mark.as_deref()
    }

    /// A write the device may still hold in its volatile cache when it is
    /// logged: not FUA, not a flush, discard or mark. The target logs such
    /// writes at the flush that makes them durable, as one run just before
    /// it, so a crash before that flush can keep any of them.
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
    /// #     .join(format!("outage-doc-entry-is-cached-write-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(3, 2, 0, ""), (9, 1, 2, ""), (0, 0, 1, "")]))?;
    /// use outage::kernel::{Entry, Log};
    ///
    /// // The log holds a write without flags, a FUA write and a flush.
    /// let log = Log::open(&path)?;
    /// let cached: Vec<bool> = log.entries().iter().map(Entry::is_cached_write).collect();
    /// assert_eq!(cached, [true, false, false]);
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn is_cached_write(&self) -> bool {
        self.len > 0 && self.flags & (FLUSH | FUA | DISCARD | MARK) == 0
    }

    /// A write of data, cached or FUA: not a discard, a mark or a bare
    /// flush. A power cut while the device is writing it can leave only
    /// its first part there.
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
    /// #     .join(format!("outage-doc-entry-is-write-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(3, 2, 0, ""), (9, 1, 2, ""), (3, 1, 4, "")]))?;
    /// use outage::kernel::{Entry, Log};
    ///
    /// // The log holds a write without flags, a FUA write and a discard.
    /// let log = Log::open(&path)?;
    /// let writes: Vec<bool> = log.entries().iter().map(Entry::is_write).collect();
    /// assert_eq!(writes, [true, true, false]);
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn is_write(&self) -> bool {
        self.len > 0 && self.flags & (DISCARD | MARK) == 0
    }

    pub(crate) fn describe(&self) -> String {
        let mut kinds = Vec::new();
        if self.is_flush() {
            kinds.push("flush");
        }
        if self.is_fua() {
            kinds.push("FUA");
        }
        if self.is_discard() {
            kinds.push("discard");
        }
        match &self.mark {
            Some(m) => format!("mark {m}"),
            None if self.len > 0 => {
                kinds.insert(0, "write");
                format!("{} @{} +{}", kinds.join(" "), self.at, self.len)
            }
            None => kinds.join(" "),
        }
    }
}

/// A `dm-log-writes` log, opened for replay.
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
/// #     .join(format!("outage-doc-log-{}", std::process::id()));
/// # std::fs::create_dir_all(&dir)?;
/// # let path = dir.join("log");
/// # std::fs::write(&path, log_image(&[(0, 0, 8, "a0"), (3, 2, 0, ""), (0, 0, 1, "")]))?;
/// use outage::kernel::Log;
///
/// // The log holds the mark `a0`, a write and a flush.
/// let log = Log::open(&path)?;
/// assert_eq!(log.sector_size(), 512);
/// assert_eq!(log.entries().len(), 3);
/// # drop(log);
/// # std::fs::remove_dir_all(&dir)?;
/// # Ok::<(), std::io::Error>(())
/// ```
#[derive(Debug)]
pub struct Log {
    file: File,
    entries: Vec<Entry>,
    sector: u64,
}

fn bad(why: String) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("outage: dm-log-writes log: {why}"),
    )
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    let mut raw = [0u8; 8];
    if let Some(src) = bytes.get(at..at + 8) {
        raw.copy_from_slice(src);
    }
    u64::from_le_bytes(raw)
}

impl Log {
    /// Opens the log device or image at `path` and reads every entry header.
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
    /// #     .join(format!("outage-doc-log-open-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(3, 2, 0, "")]))?;
    /// use outage::kernel::Log;
    ///
    /// // The file at `path` is a log with one write in it.
    /// let log = Log::open(&path)?;
    /// assert_eq!(log.entries().len(), 1);
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// The file cannot be read, or it is not a version 1 `dm-log-writes`
    /// log ([`io::ErrorKind::InvalidData`]).
    pub fn open(path: impl AsRef<Path>) -> io::Result<Self> {
        let mut file = File::open(path)?;
        let mut sup = [0u8; 28];
        file.read_exact(&mut sup)?;
        if u64_at(&sup, 0) != MAGIC {
            return Err(bad("the magic number is missing".to_owned()));
        }
        let version = u64_at(&sup, 8);
        if version != 1 {
            return Err(bad(format!("version {version} is not supported")));
        }
        let count = u64_at(&sup, 16);
        let mut raw = [0u8; 4];
        raw.copy_from_slice(&sup[24..28]);
        let sector = u64::from(u32::from_le_bytes(raw));
        if sector < 512 || !sector.is_power_of_two() || sector > (1 << 20) {
            return Err(bad(format!("sector size {sector}")));
        }
        let total = file.metadata()?.len();
        let mut entries = Vec::new();
        let mut pos = sector;
        let mut head = vec![0u8; sector as usize];
        for n in 0..count {
            if pos.saturating_add(sector) > total {
                return Err(bad(format!(
                    "entry {n} of {count} lies past the end of the log"
                )));
            }
            let _ = file.seek(SeekFrom::Start(pos))?;
            file.read_exact(&mut head)?;
            let flags = u64_at(&head, 16);
            let label_len = usize::try_from(u64_at(&head, 24)).unwrap_or(usize::MAX);
            pos += sector;
            let mark = (flags & MARK != 0).then(|| {
                let end = 32usize.saturating_add(label_len).min(head.len());
                String::from_utf8_lossy(&head[32..end])
                    .trim_end_matches('\0')
                    .to_owned()
            });
            let len = u64_at(&head, 8)
                .checked_mul(sector)
                .ok_or_else(|| bad(format!("entry {n} has an impossible length")))?;
            let at = u64_at(&head, 0)
                .checked_mul(sector)
                .ok_or_else(|| bad(format!("entry {n} has an impossible offset")))?;
            let data = pos;
            if flags & DISCARD == 0 {
                pos = pos
                    .checked_add(len)
                    .filter(|end| *end <= total)
                    .ok_or_else(|| bad(format!("entry {n}'s data lies past the end of the log")))?;
            }
            entries.push(Entry {
                flags,
                at,
                len,
                data,
                mark,
            });
        }
        Ok(Self {
            file,
            entries,
            sector,
        })
    }

    /// The entries, in log order.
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
    /// #     .join(format!("outage-doc-log-entries-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(0, 0, 8, "a0"), (3, 2, 0, "")]))?;
    /// use outage::kernel::Log;
    ///
    /// // The log holds the mark `a0`, then a write.
    /// let log = Log::open(&path)?;
    /// let entries = log.entries();
    /// assert_eq!(entries.len(), 2);
    /// assert!(entries[0].mark().is_some() && entries[1].is_write());
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn entries(&self) -> &[Entry] {
        &self.entries
    }

    /// The log's sector size in bytes.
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
    /// #     .join(format!("outage-doc-log-sector-size-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(3, 2, 0, "")]))?;
    /// use outage::kernel::Log;
    ///
    /// // The log was recorded on a device with 512-byte sectors.
    /// let log = Log::open(&path)?;
    /// assert_eq!(log.sector_size(), 512);
    /// # drop(log);
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    #[must_use]
    pub fn sector_size(&self) -> u64 {
        self.sector
    }

    /// Applies one entry to a device image: a write's data, a discard as
    /// zeroes (what a discarding device may return), nothing for a flush or
    /// a mark.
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
    /// #     .join(format!("outage-doc-log-apply-{}", std::process::id()));
    /// # std::fs::create_dir_all(&dir)?;
    /// # let path = dir.join("log");
    /// # std::fs::write(&path, log_image(&[(3, 2, 0, "")]))?;
    /// use outage::kernel::Log;
    ///
    /// // The log holds one write: two sectors of 0xAB at sector 3.
    /// let log = Log::open(&path)?;
    /// let image = std::fs::File::create(dir.join("image"))?;
    /// image.set_len(8 * 512)?;
    /// log.apply(&image, &log.entries()[0])?;
    /// let device = std::fs::read(dir.join("image"))?;
    /// assert!(device[..3 * 512].iter().all(|byte| *byte == 0));
    /// assert!(device[3 * 512..5 * 512].iter().all(|byte| *byte == 0xAB));
    /// # drop((log, image));
    /// # std::fs::remove_dir_all(&dir)?;
    /// # Ok::<(), std::io::Error>(())
    /// ```
    ///
    /// # Errors
    ///
    /// The log or the image cannot be read or written, or the entry reaches
    /// past the end of the image (`InvalidData`): the image is the device,
    /// and it is not grown.
    pub fn apply(&self, image: &File, entry: &Entry) -> io::Result<()> {
        self.apply_part(image, entry, entry.len)
    }

    /// Applies the first `bytes` of an entry (a torn write).
    pub(crate) fn apply_part(&self, mut image: &File, entry: &Entry, bytes: u64) -> io::Result<()> {
        let bytes = bytes.min(entry.len);
        if bytes == 0 {
            return Ok(());
        }
        // The image is the device: nothing is written past its end. A
        // discard carries no data, so nothing else bounds its length.
        let size = image.metadata()?.len();
        if entry.at.checked_add(bytes).is_none_or(|end| end > size) {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!(
                    "outage: dm-log-writes log: an entry ({}) reaches past the end of the \
                     {size}-byte image",
                    entry.describe()
                ),
            ));
        }
        let mut log = &self.file;
        if !entry.is_discard() {
            let _ = log.seek(SeekFrom::Start(entry.data))?;
        }
        let _ = image.seek(SeekFrom::Start(entry.at))?;
        // In pieces: a discard can cover the whole device.
        let mut buf = vec![0u8; usize::try_from(bytes.min(1 << 20)).unwrap_or(1 << 20)];
        let mut left = bytes;
        while left > 0 {
            let n = usize::try_from(left.min(buf.len() as u64)).unwrap_or(buf.len());
            if !entry.is_discard() {
                log.read_exact(&mut buf[..n])?;
            }
            image.write_all(&buf[..n])?;
            left -= n as u64;
        }
        Ok(())
    }
}

#[cfg(test)]
pub(crate) mod testlog {
    //! Builds a log in memory, entry by entry, for the reader's and the
    //! replay's tests.

    use super::{DISCARD, FLUSH, FUA, MAGIC, MARK};

    pub(crate) struct Builder {
        sector: usize,
        body: Vec<u8>,
        count: u64,
    }

    impl Builder {
        pub(crate) fn new(sector: usize) -> Self {
            Self {
                sector,
                body: Vec::new(),
                count: 0,
            }
        }

        fn header(&mut self, sector: u64, sectors: u64, flags: u64, label: &str) {
            let mut h = vec![0u8; self.sector];
            h[0..8].copy_from_slice(&sector.to_le_bytes());
            h[8..16].copy_from_slice(&sectors.to_le_bytes());
            h[16..24].copy_from_slice(&flags.to_le_bytes());
            h[24..32].copy_from_slice(&(label.len() as u64).to_le_bytes());
            h[32..32 + label.len()].copy_from_slice(label.as_bytes());
            self.body.extend(h);
            self.count += 1;
        }

        /// A write of whole sectors filled with `byte`.
        pub(crate) fn write(
            &mut self,
            sector: u64,
            sectors: u64,
            byte: u8,
            fua: bool,
        ) -> &mut Self {
            self.header(sector, sectors, if fua { FUA } else { 0 }, "");
            self.body.extend(vec![byte; sectors as usize * self.sector]);
            self
        }

        pub(crate) fn flush(&mut self) -> &mut Self {
            self.header(0, 0, FLUSH, "");
            self
        }

        pub(crate) fn discard(&mut self, sector: u64, sectors: u64) -> &mut Self {
            self.header(sector, sectors, DISCARD, "");
            self
        }

        pub(crate) fn mark(&mut self, label: &str) -> &mut Self {
            self.header(0, 0, MARK, label);
            self
        }

        pub(crate) fn bytes(&self) -> Vec<u8> {
            let mut sup = vec![0u8; self.sector];
            sup[0..8].copy_from_slice(&MAGIC.to_le_bytes());
            sup[8..16].copy_from_slice(&1u64.to_le_bytes());
            sup[16..24].copy_from_slice(&self.count.to_le_bytes());
            sup[24..28].copy_from_slice(&(self.sector as u32).to_le_bytes());
            sup.extend_from_slice(&self.body);
            sup
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{testlog::Builder, *};

    fn temp(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("outage-log-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn test_log_reads_writes_flushes_discards_and_marks() {
        let dir = temp("read");
        let mut b = Builder::new(512);
        let _ = b
            .write(3, 2, 0xAB, false)
            .flush()
            .discard(3, 1)
            .mark("a7")
            .write(9, 1, 1, true);
        std::fs::write(dir.join("log"), b.bytes()).unwrap();
        let log = Log::open(dir.join("log")).unwrap();
        let e = log.entries();
        assert_eq!((log.sector_size(), e.len()), (512, 5));
        assert_eq!((e[0].offset(), e[0].len()), (3 * 512, 2 * 512));
        assert!(e[0].is_cached_write() && !e[0].is_empty());
        assert!(e[1].is_flush() && e[1].is_empty() && !e[1].is_cached_write());
        assert!(e[2].is_discard() && !e[2].is_cached_write());
        assert_eq!(e[3].mark(), Some("a7"));
        assert!(e[4].is_fua() && !e[4].is_cached_write());
        assert_eq!(e[0].describe(), "write @1536 +1024");
        assert_eq!(e[3].describe(), "mark a7");

        let image = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(dir.join("image"))
            .unwrap();
        image.set_len(16 * 512).unwrap();
        log.apply(&image, &e[0]).unwrap();
        let after = std::fs::read(dir.join("image")).unwrap();
        assert!(after[3 * 512..5 * 512].iter().all(|b| *b == 0xAB));
        assert!(after[..3 * 512].iter().all(|b| *b == 0));
        log.apply(&image, &e[2]).unwrap();
        let after = std::fs::read(dir.join("image")).unwrap();
        assert!(after[3 * 512..4 * 512].iter().all(|b| *b == 0));
        assert!(after[4 * 512..5 * 512].iter().all(|b| *b == 0xAB));
        log.apply_part(&image, &e[0], 512).unwrap();
        let after = std::fs::read(dir.join("image")).unwrap();
        assert!(after[3 * 512..5 * 512].iter().all(|b| *b == 0xAB));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn test_log_open_rejects_what_is_not_a_log() {
        let dir = temp("bad");
        let path = dir.join("log");
        std::fs::write(&path, vec![0u8; 4096]).unwrap();
        assert_eq!(
            Log::open(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        std::fs::write(&path, [0u8; 3]).unwrap();
        assert!(Log::open(&path).is_err());
        // A header that promises more entries than the file holds.
        let mut b = Builder::new(512);
        let _ = b.write(0, 1, 1, false);
        let mut bytes = b.bytes();
        bytes[16..24].copy_from_slice(&9u64.to_le_bytes());
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(
            Log::open(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        // Data cut short.
        bytes[16..24].copy_from_slice(&1u64.to_le_bytes());
        bytes.truncate(bytes.len() - 10);
        std::fs::write(&path, &bytes).unwrap();
        assert_eq!(
            Log::open(&path).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
        assert!(Log::open(dir.join("missing")).is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
