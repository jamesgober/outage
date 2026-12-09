//! How many crash states the in-process backend checks per second, against
//! the size of the store the workload builds.
//!
//! ```text
//! cargo bench --bench states
//! cargo bench --bench states -- 1 16 64 256 1024
//! ```
//!
//! Three tables.
//!
//! **Against the size of the store.** The arguments are store sizes in MiB
//! (default: 1, 16, 64 and 256). For each size the workload writes that
//! much to one file and syncs it, then appends 64 records of four blocks
//! each, syncing and acknowledging after every one. Two checks are timed on
//! the same workload: one that reads the records after the preloaded part,
//! as a store with a checkpoint would, and one that reads the whole file.
//!
//! **Against the length of the workload.** A 1 MiB store and 64, 256, 1,024
//! and 4,096 records, each synced and acknowledged, with the check that
//! reads the records.
//!
//! **Against what is not yet synced.** 1, 8 and 32 MiB written in one piece
//! and never synced, 200 states of the crash point after it, with a check
//! that reads the file's length. This is the cost of building one state
//! when a great deal is pending.
//!
//! The numbers are wall-clock time on the machine that runs it, one run
//! each. Memory: the simulated disk and the record of the workload each hold
//! the store's bytes once, so a size needs about three times itself.

#![allow(clippy::print_stdout, missing_docs)]

use std::{
    io::{Read, Seek, SeekFrom, Write},
    path::Path,
    time::Instant,
};

use outage::{Acks, Outage, fs};

const MIB: usize = 1 << 20;
const RECORD: usize = 4 * 512;
const RECORDS: u64 = 64;

fn record(n: u64) -> Vec<u8> {
    let mut bytes = vec![0u8; RECORD];
    for (i, word) in bytes.chunks_exact_mut(8).enumerate() {
        word.copy_from_slice(&(n ^ (i as u64).wrapping_mul(0x9E37_79B9_7F4A_7C15)).to_le_bytes());
    }
    bytes
}

fn workload(mib: usize) -> impl FnOnce(&Path, &mut Acks<u64>) -> std::io::Result<()> {
    workload_of(mib, RECORDS)
}

fn workload_of(
    mib: usize,
    records: u64,
) -> impl FnOnce(&Path, &mut Acks<u64>) -> std::io::Result<()> {
    move |dir, acks| {
        let mut file = fs::File::create(dir.join("store"))?;
        let mut piece = vec![0u8; MIB];
        for n in 0..mib {
            piece.fill(n as u8 | 1);
            file.write_all(&piece)?;
        }
        file.sync_all()?;
        fs::File::open(dir)?.sync_all()?;
        acks.push(0);
        for n in 1..=records {
            file.write_all(&record(n))?;
            file.sync_data()?;
            acks.push(n);
        }
        Ok(())
    }
}

/// The records after the preloaded part: every acknowledged one is there.
fn tail(mib: usize, file: &mut fs::File, acked: u64) -> Result<(), String> {
    let _ = file
        .seek(SeekFrom::Start((mib * MIB) as u64))
        .map_err(|e| e.to_string())?;
    let mut found = vec![0u8; RECORD];
    for n in 1..=acked {
        file.read_exact(&mut found)
            .map_err(|e| format!("record {n}: {e}"))?;
        if found != record(n) {
            return Err(format!("record {n} was acknowledged and is not there"));
        }
    }
    Ok(())
}

fn check(mib: usize, whole: bool) -> impl Fn(&Path, &[u64]) -> Result<(), String> {
    move |dir, acked| {
        let mut file = fs::File::open(dir.join("store")).map_err(|e| e.to_string())?;
        if whole {
            let mut piece = vec![0u8; MIB];
            for n in 0..mib {
                file.read_exact(&mut piece).map_err(|e| e.to_string())?;
                if piece.first() != Some(&(n as u8 | 1)) {
                    return Err(format!("the preloaded part differs at MiB {n}"));
                }
            }
        }
        tail(mib, &mut file, acked.last().copied().unwrap_or(0))
    }
}

fn main() {
    let mut sizes: Vec<usize> = std::env::args()
        .skip(1)
        .filter_map(|a| a.parse().ok())
        .collect();
    if sizes.is_empty() {
        sizes = vec![1, 16, 64, 256];
    }
    println!(
        "{:>9}  {:>8}  {:>12}  {:>14}  {:>12}  {:>14}",
        "store", "states", "tail: secs", "states/sec", "whole: secs", "states/sec"
    );
    for mib in sizes {
        let mut line = format!("{mib:>5} MiB");
        for whole in [false, true] {
            let started = Instant::now();
            let report = match Outage::new().run(workload(mib), check(mib, whole)) {
                Ok(report) => report,
                Err(e) => {
                    println!("{mib} MiB: {e}");
                    return;
                }
            };
            let secs = started.elapsed().as_secs_f64();
            let states = report.states_checked + report.recovery_states_checked;
            if !whole {
                line.push_str(&format!("  {states:>8}"));
            }
            line.push_str(&format!("  {secs:>12.3}  {:>14.0}", states as f64 / secs));
        }
        println!("{line}");
    }
    by_length();
    by_pending();
}

/// States a second against the number of records the workload appends.
fn by_length() {
    println!();
    println!(
        "{:>9}  {:>8}  {:>12}  {:>14}",
        "records", "states", "secs", "states/sec"
    );
    for records in [64u64, 256, 1024, 4096] {
        let started = Instant::now();
        let report = match Outage::new().run(workload_of(1, records), check(1, false)) {
            Ok(report) => report,
            Err(e) => {
                println!("{records} records: {e}");
                return;
            }
        };
        let secs = started.elapsed().as_secs_f64();
        let states = report.states_checked + report.recovery_states_checked;
        println!(
            "{records:>9}  {states:>8}  {secs:>12.3}  {:>14.0}",
            states as f64 / secs
        );
    }
}

/// The time one state takes against the bytes that are pending in it.
fn by_pending() {
    println!();
    println!(
        "{:>9}  {:>8}  {:>12}  {:>14}",
        "unsynced", "states", "secs", "ms a state"
    );
    for mib in [1usize, 8, 32] {
        let started = Instant::now();
        let result = Outage::new()
            .budget(outage::Budget::new(200, 200))
            .without_recovery_crashes()
            .run(
                move |dir: &Path, acks: &mut Acks<u64>| {
                    let mut file = fs::File::create(dir.join("store"))?;
                    file.sync_all()?;
                    fs::File::open(dir)?.sync_all()?;
                    acks.push(0);
                    file.write_all(&vec![7u8; mib * MIB])
                },
                |dir: &Path, _: &[u64]| {
                    fs::metadata(dir.join("store"))
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                },
            );
        let report = match result {
            Ok(report) => report,
            Err(e) => {
                println!("{mib} MiB unsynced: {e}");
                return;
            }
        };
        let secs = started.elapsed().as_secs_f64();
        let states = report.states_checked;
        println!(
            "{mib:>5} MiB  {states:>8}  {secs:>12.3}  {:>14.2}",
            secs * 1000.0 / states as f64
        );
    }
}
