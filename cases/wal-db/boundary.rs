//! One sequence against a segmented wal-db log, with a power cut tried at
//! every point of it:
//!
//! 1. six records, each appended and synced;
//! 2. `truncate_after(record 3)`, with the segment size chosen so that
//!    record 3 ends exactly where the first segment ends;
//! 3. nothing else.
//!
//! The check reopens the log on each crash state. Once `truncate_after` has
//! returned, the log must hold records 0 to 3 and nothing more: the docs say
//! the truncation is durable when the call returns.
//!
//! The runner (`src/main.rs`) copies this file into a generated crate and
//! sets `CASE_RULES` to the name rules to run under.

use std::path::Path;

use outage::{Acks, Budget, Error, Model, Outage, Report};
use wal_db::{MemStore, Wal};

/// Record `i`: 40 to 939 bytes that say which record they are.
fn payload(i: u64) -> Vec<u8> {
    let len = 40 + (i * 197 % 900) as usize;
    let mut p: Vec<u8> = (0..len).map(|j| (i as usize * 131 + j * 7) as u8).collect();
    p[..8].copy_from_slice(&i.to_le_bytes());
    p
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Ack {
    /// Records 0 to n are durable.
    Appended(u64),
    /// `truncate_after(record 3)` is about to run.
    Cutting,
    /// It returned `Ok`.
    Cut,
}

/// The segment size that makes record 3 end exactly where segment 0 ends:
/// the offset just past record 3, measured on an in-memory log.
fn segment_size() -> u64 {
    let wal = Wal::with_store(MemStore::new()).expect("an in-memory log");
    let mut end = 0;
    for i in 0..5 {
        end = wal.append(&payload(i)).expect("append").get();
    }
    end
}

fn run(model: Model) -> Result<Report, Error> {
    let size = segment_size();
    Outage::new()
        .model(model)
        // Every state of the model, and every second crash during the
        // recovery that reopening does.
        .budget(Budget::exhaustive())
        .recovery(Budget::exhaustive())
        .run(
            move |dir: &Path, acks: &mut Acks<Ack>| -> Result<(), String> {
                let wal = Wal::open_segmented(dir.join("log"), size).map_err(|e| e.to_string())?;
                let mut lsns = Vec::new();
                for i in 0..6u64 {
                    lsns.push(
                        wal.append_and_sync(&payload(i))
                            .map_err(|e| e.to_string())?,
                    );
                    acks.push(Ack::Appended(i));
                }
                acks.push(Ack::Cutting);
                wal.truncate_after(lsns[3]).map_err(|e| e.to_string())?;
                acks.push(Ack::Cut);
                Ok(())
            },
            move |dir: &Path, acked: &[Ack]| -> Result<(), String> {
                let wal = Wal::open_segmented(dir.join("log"), size)
                    .map_err(|e| format!("the log does not open: {e}"))?;
                let mut found = Vec::new();
                for entry in wal.iter().map_err(|e| e.to_string())? {
                    found.push(entry.map_err(|e| e.to_string())?.into_data());
                }
                let appended = acked
                    .iter()
                    .filter(|a| matches!(a, Ack::Appended(_)))
                    .count();
                let want: Vec<Vec<u8>> = (0..appended as u64).map(payload).collect();
                match acked.last() {
                    // The cut returned: records 0 to 3 and nothing else.
                    Some(Ack::Cut) if found == want[..4] => Ok(()),
                    Some(Ack::Cut) => Err(format!(
                        "truncate_after returned, and the reopened log holds {} records, not 4",
                        found.len()
                    )),
                    // The cut is in flight: with or without records 4 and 5.
                    Some(Ack::Cutting) if found == want || found == want[..4] => Ok(()),
                    Some(Ack::Cutting) => Err(format!(
                        "truncate_after was running, and the reopened log holds {} records",
                        found.len()
                    )),
                    // Before the cut: every acknowledged record, in order.
                    _ if found.len() >= want.len() && found[..want.len()] == want[..] => Ok(()),
                    _ => Err(format!(
                        "{} records acknowledged, {} found",
                        want.len(),
                        found.len()
                    )),
                }
            },
        )
}

/// Prints one `CASE|rule|PASS or FAIL|summary` line per rule for the runner,
/// and the whole report of a failure after it. Never fails by itself: which
/// outcome is expected depends on the wal-db version, and the runner knows.
#[test]
fn boundary() {
    let rules = std::env::var("CASE_RULES").unwrap_or_else(|_| "ordered".to_owned());
    for rule in rules.split(',') {
        let model = match rule {
            "strict" => Model::strict(),
            "ordered" => Model::ordered(),
            other => panic!("unknown rule {other}"),
        };
        match run(model) {
            Ok(report) => println!("CASE|{rule}|PASS|{report}"),
            Err(Error::Failed(failure)) => {
                println!("CASE|{rule}|FAIL|{}", failure.message());
                println!("REPORT-BEGIN|{rule}");
                print!("{failure}");
                println!("REPORT-END|{rule}");
            }
            Err(other) => println!("CASE|{rule}|ERROR|{}", other.to_string().replace('\n', " ")),
        }
    }
}
