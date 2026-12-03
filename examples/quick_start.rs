//! The README's example as a program: a small log checked twice, once as
//! written and once with its `sync_data` removed.
//!
//! ```text
//! cargo run --example quick_start
//! ```

#![allow(clippy::print_stdout)]

use std::{io::Write, path::Path};

use outage::{Acks, Error, Report, fs};

/// Appends four 8-byte records and reports each as durable.
fn run(sync: bool) -> Result<Report, Error> {
    outage::check(
        |dir: &Path, acks: &mut Acks<u8>| {
            let mut log = fs::File::create(dir.join("log"))?;
            fs::File::open(dir)?.sync_all()?; // make the new name durable
            for record in 1u8..=4 {
                log.write_all(&[record; 8])?;
                if sync {
                    log.sync_data()?;
                }
                acks.push(record); // "record is durable"
            }
            std::io::Result::Ok(())
        },
        |dir: &Path, acked: &[u8]| {
            let bytes = fs::read(dir.join("log")).map_err(|e| e.to_string())?;
            for record in acked {
                let at = (usize::from(*record) - 1) * 8;
                if bytes.get(at..at + 8) != Some(&[*record; 8][..]) {
                    return Err(format!("record {record} is gone"));
                }
            }
            Ok(())
        },
    )
}

fn main() {
    match run(true) {
        Ok(report) => println!("with sync_data: {report}\n"),
        Err(error) => println!("with sync_data: {error}"),
    }
    match run(false) {
        Ok(report) => println!("without sync_data: {report}"),
        Err(error) => println!("without sync_data:\n{error}"),
    }
}
