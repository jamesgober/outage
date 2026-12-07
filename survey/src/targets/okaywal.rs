//! okaywal: one entry with one chunk per record, committed.

use std::{
    io,
    path::Path,
    sync::{Arc, Mutex},
};

use okaywal::{
    Configuration, Entry, EntryId, LogManager, RecoveredSegment, Recovery, SegmentReader,
    WriteAheadLog,
};

use super::Target;
use crate::common::{Mode, RECORDS, Verdict, drive, judge, payload, text};

pub const TARGET: Target = Target {
    id: "okaywal",
    name: "okaywal",
    packages: &["okaywal"],
    also: None,
    known: None,
    durable_by: "`EntryWriter::commit()`",
    run,
};

fn run(mode: &Mode) -> Verdict {
    drive(mode, workload, check)
}

/// Collects what recovery hands back: the chunks of every entry that was
/// committed, in the log's order.
#[derive(Debug, Default)]
struct Collect {
    chunks: Arc<Mutex<Vec<Vec<u8>>>>,
}

impl LogManager for Collect {
    fn should_recover_segment(&mut self, _segment: &RecoveredSegment) -> io::Result<Recovery> {
        Ok(Recovery::Recover)
    }

    fn recover(&mut self, entry: &mut Entry<'_>) -> io::Result<()> {
        // `None` is an entry that was never committed: the docs say to
        // ignore all of it.
        if let Some(chunks) = entry.read_all_chunks()? {
            self.chunks
                .lock()
                .map_err(|_| io::Error::other("poisoned"))?
                .extend(chunks);
        }
        Ok(())
    }

    fn checkpoint_to(
        &mut self,
        _last: EntryId,
        _entries: &mut SegmentReader,
        _wal: &WriteAheadLog,
    ) -> io::Result<()> {
        Ok(())
    }
}

/// The log, with checkpointing out of the way: this survey keeps its records
/// in the log and nowhere else.
fn open(dir: &Path, manager: Collect) -> io::Result<WriteAheadLog> {
    Configuration::default_for(dir.join("log"))
        .checkpoint_after_bytes(u64::MAX)
        .open(manager)
}

fn workload(dir: &Path, ack: &mut dyn FnMut(u64)) -> Result<(), String> {
    let wal = open(dir, Collect::default()).map_err(text)?;
    for i in 0..RECORDS {
        let mut entry = wal.begin_entry().map_err(text)?;
        let _ = entry.write_chunk(&payload(i)).map_err(text)?;
        let _ = entry.commit().map_err(text)?;
        ack(i);
    }
    wal.shutdown().map_err(text)
}

fn check(dir: &Path, acked: usize) -> Result<(), String> {
    let manager = Collect::default();
    let chunks = Arc::clone(&manager.chunks);
    let wal = open(dir, manager).map_err(|e| format!("the log does not open: {e}"))?;
    wal.shutdown().map_err(text)?;
    let chunks = chunks.lock().map_err(|_| "poisoned".to_owned())?;
    // A log has no keys: the position is the record number.
    let found: Vec<(u64, Vec<u8>)> = chunks
        .iter()
        .enumerate()
        .map(|(n, chunk)| (n as u64, chunk.clone()))
        .collect();
    judge(acked, &found)
}
