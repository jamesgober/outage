//! Six small stores, each with a careful version and versions that carry
//! one well-known durability bug. The tests in `tests/planted_bugs.rs` show
//! that outage passes the careful ones and catches every bug; the example
//! `planted_bugs` prints the reports.
//!
//! They use `outage::fs` directly. A real crate would write `fs::` and swap
//! the import under `cfg(outage)`.

#![allow(dead_code, missing_docs)]

use std::{
    io::{self, Read, Seek, SeekFrom, Write},
    path::{Path, PathBuf},
};

use outage::fs;

const SALT: u64 = 0x5EED_5EED_5EED_5EED;

fn sync_dir(dir: &Path) -> io::Result<()> {
    fs::File::open(dir)?.sync_all()
}

// ----- an append-only log ------------------------------------------------------------

/// How a [`Log`] treats durability.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LogFlavor {
    /// Syncs the file after every append and the directory after creating it.
    Careful,
    /// Bug: reports an append as durable without syncing the file.
    NoFsync,
    /// Bug: syncs the file but never the directory that holds its name.
    NoDirSync,
    /// Bug: calls sync and ignores its error.
    IgnoresSyncError,
    /// Bug: when a sync fails, syncs again and believes the second answer.
    /// A system that has dropped the unwritten blocks after the first
    /// failure has nothing left to write, and says so with `Ok`.
    RetriesSync,
}

/// A log of numbers. A record is 16 bytes: the value, then the value XOR a
/// constant, so a record of zeroes or half a record is recognised.
pub struct Log {
    file: fs::File,
    flavor: LogFlavor,
}

impl Log {
    pub fn create(dir: &Path, flavor: LogFlavor) -> io::Result<Self> {
        let file = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(dir.join("log"))?;
        if flavor != LogFlavor::NoDirSync {
            file.sync_all()?;
            sync_dir(dir)?;
        }
        Ok(Self { file, flavor })
    }

    /// Appends `value`. When this returns `Ok` the store claims the value
    /// survives a power cut.
    pub fn append(&mut self, value: u64) -> io::Result<()> {
        let mut record = [0u8; 16];
        record[..8].copy_from_slice(&value.to_le_bytes());
        record[8..].copy_from_slice(&(value ^ SALT).to_le_bytes());
        self.file.write_all(&record)?;
        match self.flavor {
            LogFlavor::NoFsync => Ok(()),
            LogFlavor::IgnoresSyncError => {
                // The bug: the result is dropped.
                drop(self.file.sync_data());
                Ok(())
            }
            LogFlavor::RetriesSync => self.file.sync_data().or_else(|_| self.file.sync_data()),
            LogFlavor::Careful | LogFlavor::NoDirSync => self.file.sync_data(),
        }
    }

    /// Recovery: the values of the valid records, up to the first that is
    /// not valid.
    pub fn recover(dir: &Path) -> io::Result<Vec<u64>> {
        let bytes = fs::read(dir.join("log"))?;
        let mut out = Vec::new();
        for record in bytes.chunks_exact(16) {
            let value = u64::from_le_bytes(record[..8].try_into().unwrap_or_default());
            let check = u64::from_le_bytes(record[8..].try_into().unwrap_or_default());
            if value ^ SALT != check {
                break;
            }
            out.push(value);
        }
        Ok(out)
    }
}

// ----- one value, replaced through a temporary file -------------------------------------

/// How a [`cell_put`] orders its steps.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CellFlavor {
    /// Write the temporary file, sync it, rename it into place, sync the
    /// directory.
    Careful,
    /// Bug: rename first, sync the data afterwards. Between the two the
    /// durable name points at a file with no durable bytes.
    RenameBeforeDataSync,
}

/// Replaces the cell's value. When this returns `Ok` the store claims the
/// new value survives a power cut.
pub fn cell_put(dir: &Path, value: u64, flavor: CellFlavor) -> io::Result<()> {
    let tmp: PathBuf = dir.join("cell.tmp");
    let mut record = [0u8; 16];
    record[..8].copy_from_slice(&value.to_le_bytes());
    record[8..].copy_from_slice(&(value ^ SALT).to_le_bytes());
    let mut file = fs::File::create(&tmp)?;
    file.write_all(&record)?;
    match flavor {
        CellFlavor::Careful => {
            file.sync_all()?;
            fs::rename(&tmp, dir.join("cell"))?;
            sync_dir(dir)
        }
        CellFlavor::RenameBeforeDataSync => {
            fs::rename(&tmp, dir.join("cell"))?;
            sync_dir(dir)?;
            file.sync_all()
        }
    }
}

/// Recovery: the cell's value, or an error if the file is missing or does
/// not hold a valid record.
pub fn cell_get(dir: &Path) -> io::Result<u64> {
    let bytes = fs::read(dir.join("cell"))?;
    let value = u64::from_le_bytes(
        bytes
            .get(..8)
            .and_then(|b| b.try_into().ok())
            .unwrap_or_default(),
    );
    let check = u64::from_le_bytes(
        bytes
            .get(8..16)
            .and_then(|b| b.try_into().ok())
            .unwrap_or_default(),
    );
    if bytes.len() != 16 || value ^ SALT != check {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "the cell is not a valid record",
        ));
    }
    Ok(value)
}

// ----- a page updated in place ---------------------------------------------------------

/// A page is 1024 bytes, two 512-byte blocks: 127 copies of its version and
/// a checksum of them.
pub const PAGE: usize = 1024;

fn page_bytes(version: u64) -> [u8; PAGE] {
    let mut page = [0u8; PAGE];
    let mut sum = 0u64;
    for slot in page[..PAGE - 8].chunks_exact_mut(8) {
        slot.copy_from_slice(&version.to_le_bytes());
        sum = sum.rotate_left(7) ^ version;
    }
    page[PAGE - 8..].copy_from_slice(&(sum ^ SALT).to_le_bytes());
    page
}

/// The version a page holds, if all of it belongs to one version.
fn page_version(page: &[u8]) -> Option<u64> {
    if page.len() != PAGE {
        return None;
    }
    let version = u64::from_le_bytes(page[..8].try_into().ok()?);
    (page == page_bytes(version)).then_some(version)
}

/// How a page store updates its page.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PageFlavor {
    /// Two page slots written in turn; recovery takes the valid one with the
    /// higher version, so a torn write only ever damages the older copy.
    Careful,
    /// Bug: one slot overwritten in place, and recovery trusts its first
    /// eight bytes. A write torn between the two blocks leaves half of each
    /// version.
    InPlace,
}

/// Creates the page file holding version 0.
pub fn page_create(dir: &Path) -> io::Result<()> {
    let mut file = fs::File::create(dir.join("pages"))?;
    file.write_all(&page_bytes(0))?;
    file.write_all(&[0u8; PAGE])?;
    file.sync_all()?;
    sync_dir(dir)
}

/// Stores `version`. When this returns `Ok` the store claims it survives a
/// power cut.
pub fn page_put(dir: &Path, version: u64, flavor: PageFlavor) -> io::Result<()> {
    let mut file = fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open(dir.join("pages"))?;
    let slot = match flavor {
        PageFlavor::InPlace => 0,
        // The slot that does not hold the current version.
        PageFlavor::Careful => {
            let (_, current_slot) = page_read(&mut file)?;
            1 - current_slot
        }
    };
    let _ = file.seek(SeekFrom::Start(slot * PAGE as u64))?;
    file.write_all(&page_bytes(version))?;
    file.sync_data()
}

/// The newest valid page and its slot.
fn page_read(file: &mut fs::File) -> io::Result<(u64, u64)> {
    let mut bytes = Vec::new();
    let _ = file.seek(SeekFrom::Start(0))?;
    let _ = file.read_to_end(&mut bytes)?;
    let first = bytes.get(..PAGE).and_then(page_version);
    let second = bytes.get(PAGE..2 * PAGE).and_then(page_version);
    match (first, second) {
        (Some(a), Some(b)) if b > a => Ok((b, 1)),
        (Some(a), _) => Ok((a, 0)),
        (None, Some(b)) => Ok((b, 1)),
        (None, None) => Err(io::Error::new(io::ErrorKind::InvalidData, "no valid page")),
    }
}

/// Recovery. The careful store returns the newest valid page's version. The
/// in-place store returns what the first eight bytes say, and with it
/// whether the whole page really belongs to that version.
pub fn page_get(dir: &Path, flavor: PageFlavor) -> io::Result<(u64, bool)> {
    let mut file = fs::File::open(dir.join("pages"))?;
    match flavor {
        PageFlavor::Careful => page_read(&mut file).map(|(version, _)| (version, true)),
        PageFlavor::InPlace => {
            let mut page = [0u8; PAGE];
            file.read_exact(&mut page)?;
            let version = u64::from_le_bytes(page[..8].try_into().unwrap_or_default());
            Ok((version, page_version(&page) == Some(version)))
        }
    }
}

// ----- a journal folded into a data file when the store is opened ----------------------

/// How a [`fold_open`] orders the steps of its recovery.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FoldFlavor {
    /// Write the journal's values into the data file, sync the data file,
    /// and only then empty the journal.
    Careful,
    /// Bug: the journal is emptied before the rebuilt data file is synced.
    /// Nothing is wrong while recovery runs to its end. A power cut during
    /// recovery can leave the empty journal on disk and not the data.
    TruncatesBeforeSync,
}

/// A journal record is 24 bytes: the value's index, the value, and a check
/// word over both.
const ENTRY: usize = 24;

/// Creates the store: an empty data file and an empty journal, both durable.
pub fn fold_create(dir: &Path) -> io::Result<fs::File> {
    fs::File::create(dir.join("data"))?.sync_all()?;
    let journal = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join("journal"))?;
    journal.sync_all()?;
    sync_dir(dir)?;
    Ok(journal)
}

/// Appends value number `index` to the journal. When this returns `Ok` the
/// store claims the value survives a power cut.
pub fn fold_append(journal: &mut fs::File, index: u64, value: u64) -> io::Result<()> {
    let mut entry = [0u8; ENTRY];
    entry[..8].copy_from_slice(&index.to_le_bytes());
    entry[8..16].copy_from_slice(&value.to_le_bytes());
    entry[16..].copy_from_slice(&(index ^ value ^ SALT).to_le_bytes());
    journal.write_all(&entry)?;
    journal.sync_data()
}

/// Recovery: folds the journal into the data file, empties the journal, and
/// returns the values the data file holds, up to the first that is not
/// valid. This is the only code that writes the data file.
pub fn fold_open(dir: &Path, flavor: FoldFlavor) -> io::Result<Vec<u64>> {
    let word = |bytes: &[u8]| u64::from_le_bytes(bytes.try_into().unwrap_or_default());
    let journal_bytes = fs::read(dir.join("journal"))?;
    let mut entries = Vec::new();
    for entry in journal_bytes.chunks_exact(ENTRY) {
        let (index, value) = (word(&entry[..8]), word(&entry[8..16]));
        if index ^ value ^ SALT != word(&entry[16..]) {
            break;
        }
        entries.push((index, value));
    }
    if !journal_bytes.is_empty() {
        let mut data = fs::OpenOptions::new().write(true).open(dir.join("data"))?;
        for (index, value) in &entries {
            let mut record = [0u8; 16];
            record[..8].copy_from_slice(&value.to_le_bytes());
            record[8..].copy_from_slice(&(value ^ SALT).to_le_bytes());
            let _ = data.seek(SeekFrom::Start(index * 16))?;
            data.write_all(&record)?;
        }
        let journal = fs::OpenOptions::new()
            .write(true)
            .open(dir.join("journal"))?;
        match flavor {
            FoldFlavor::Careful => {
                data.sync_all()?;
                journal.set_len(0)?;
                journal.sync_all()?;
            }
            FoldFlavor::TruncatesBeforeSync => {
                journal.set_len(0)?;
                journal.sync_all()?;
                data.sync_all()?;
            }
        }
    }
    let mut out = Vec::new();
    for record in fs::read(dir.join("data"))?.chunks_exact(16) {
        let value = word(&record[..8]);
        if value ^ SALT != word(&record[8..]) {
            break;
        }
        out.push(value);
    }
    Ok(out)
}

// ----- a value in a file per generation -------------------------------------------------

/// How a [`shelf_put`] orders its two name changes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ShelfFlavor {
    /// The new generation's name is synced before the old one is removed.
    Careful,
    /// Bug: one directory sync for both. Fine while the directory keeps its
    /// changes in order; where it does not, a crash can keep the removal
    /// and lose the new name.
    OneDirSync,
}

/// Stores `value` as generation `generation` in a file of its own and
/// removes the generation before it.
pub fn shelf_put(dir: &Path, generation: u64, value: u64, flavor: ShelfFlavor) -> io::Result<()> {
    let mut record = [0u8; 16];
    record[..8].copy_from_slice(&value.to_le_bytes());
    record[8..].copy_from_slice(&(value ^ SALT).to_le_bytes());
    let mut file = fs::File::create(dir.join(format!("gen-{generation}")))?;
    file.write_all(&record)?;
    file.sync_all()?;
    if flavor == ShelfFlavor::Careful {
        sync_dir(dir)?;
    }
    if let Some(before) = generation.checked_sub(1) {
        fs::remove_file(dir.join(format!("gen-{before}")))?;
    }
    sync_dir(dir)
}

/// The value of the newest generation that is whole, if there is one.
pub fn shelf_get(dir: &Path) -> io::Result<Option<u64>> {
    let mut newest: Option<(u64, u64)> = None;
    for entry in fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let Some(generation) = name
            .to_str()
            .and_then(|n| n.strip_prefix("gen-"))
            .and_then(|n| n.parse::<u64>().ok())
        else {
            continue;
        };
        let bytes = fs::read(entry.path())?;
        if bytes.len() != 16 {
            continue;
        }
        let value = u64::from_le_bytes(bytes[..8].try_into().unwrap_or_default());
        let check = u64::from_le_bytes(bytes[8..].try_into().unwrap_or_default());
        if value ^ SALT == check && newest.is_none_or(|(g, _)| generation > g) {
            newest = Some((generation, value));
        }
    }
    Ok(newest.map(|(_, value)| value))
}

// ----- a log that is emptied and used again ----------------------------------------------

/// How a [`Spool`] starts over.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SpoolFlavor {
    /// A new file takes the old one's name: write, sync, rename, sync the
    /// directory. Nothing of the old records is under the new file.
    Careful,
    /// Bug: the file is cut to nothing and written again. Its records are
    /// checked one by one and carry nothing that says which round they are
    /// from, so where the file system shows what was there before, an old
    /// record reads as a new one.
    CutsAndRewrites,
}

/// A log of numbers that can be emptied. Records as in [`Log`].
pub struct Spool {
    dir: PathBuf,
    file: fs::File,
    flavor: SpoolFlavor,
}

impl Spool {
    pub fn create(dir: &Path, flavor: SpoolFlavor) -> io::Result<Self> {
        let file = fs::OpenOptions::new()
            .append(true)
            .create(true)
            .open(dir.join("spool"))?;
        file.sync_all()?;
        sync_dir(dir)?;
        Ok(Self {
            dir: dir.to_path_buf(),
            file,
            flavor,
        })
    }

    pub fn append(&mut self, value: u64) -> io::Result<()> {
        let mut record = [0u8; 16];
        record[..8].copy_from_slice(&value.to_le_bytes());
        record[8..].copy_from_slice(&(value ^ SALT).to_le_bytes());
        self.file.write_all(&record)?;
        self.file.sync_data()
    }

    /// Empties the log. When this returns `Ok` the store claims the log is
    /// empty after a power cut.
    pub fn reset(&mut self) -> io::Result<()> {
        match self.flavor {
            SpoolFlavor::Careful => {
                let fresh = self.dir.join("spool.new");
                fs::File::create(&fresh)?.sync_all()?;
                fs::rename(&fresh, self.dir.join("spool"))?;
                sync_dir(&self.dir)?;
                self.file = fs::OpenOptions::new()
                    .append(true)
                    .open(self.dir.join("spool"))?;
                Ok(())
            }
            SpoolFlavor::CutsAndRewrites => {
                self.file.set_len(0)?;
                self.file.sync_all()
            }
        }
    }

    /// The values of the valid records, up to the first that is not valid.
    pub fn recover(dir: &Path) -> io::Result<Vec<u64>> {
        let bytes = fs::read(dir.join("spool"))?;
        let mut out = Vec::new();
        for record in bytes.chunks_exact(16) {
            let value = u64::from_le_bytes(record[..8].try_into().unwrap_or_default());
            let check = u64::from_le_bytes(record[8..].try_into().unwrap_or_default());
            if value ^ SALT != check {
                break;
            }
            out.push(value);
        }
        Ok(out)
    }
}
