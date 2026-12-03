//! Runs outage against small stores that each carry one durability bug, and
//! prints what it reports for each.
//!
//! ```text
//! cargo run --example planted_bugs
//! ```

#![allow(clippy::print_stdout)]

mod toys;

use std::path::Path;

use outage::{Acks, Error, Report};
use toys::{CellFlavor, Log, LogFlavor, PageFlavor};

fn show(title: &str, result: Result<Report, Error>) {
    println!("== {title}");
    match result {
        Ok(report) => println!("passed: {report}\n"),
        Err(error) => println!("{error}"),
    }
}

fn log_run(flavor: LogFlavor) -> Result<Report, Error> {
    outage::check(
        move |dir: &Path, acks: &mut Acks<u64>| {
            let mut log = Log::create(dir, flavor)?;
            for value in 1..=6u64 {
                log.append(value)?;
                acks.push(value);
            }
            std::io::Result::Ok(())
        },
        |dir: &Path, acked: &[u64]| {
            let found = Log::recover(dir).map_err(|e| format!("the log does not open: {e}"))?;
            match acked
                .iter()
                .zip(found.iter().chain(std::iter::repeat(&0)))
                .find(|(a, f)| a != f)
            {
                None => Ok(()),
                Some((want, _)) => Err(format!("value {want} was acknowledged and is gone")),
            }
        },
    )
}

fn cell_run(flavor: CellFlavor) -> Result<Report, Error> {
    outage::check(
        move |dir: &Path, acks: &mut Acks<u64>| {
            for value in 1..=4u64 {
                toys::cell_put(dir, value, flavor)?;
                acks.push(value);
            }
            std::io::Result::Ok(())
        },
        |dir: &Path, acked: &[u64]| {
            let last = acked.last().copied().unwrap_or(0);
            match toys::cell_get(dir) {
                Ok(value) if value == last || value == last + 1 => Ok(()),
                Ok(value) => Err(format!("the cell holds {value}; {last} was acknowledged")),
                Err(e) => Err(format!(
                    "the cell is unreadable ({e}); {last} was acknowledged"
                )),
            }
        },
    )
}

fn page_run(flavor: PageFlavor) -> Result<Report, Error> {
    outage::check(
        move |dir: &Path, acks: &mut Acks<u64>| {
            toys::page_create(dir)?;
            acks.push(0);
            for version in 1..=4u64 {
                toys::page_put(dir, version, flavor)?;
                acks.push(version);
            }
            std::io::Result::Ok(())
        },
        move |dir: &Path, acked: &[u64]| {
            let last = acked.last().copied().unwrap_or(0);
            let (version, whole) =
                toys::page_get(dir, flavor).map_err(|e| format!("the page does not open: {e}"))?;
            if !whole {
                return Err(format!(
                    "the page claims version {version} and holds parts of two versions"
                ));
            }
            if version != last && version != last + 1 {
                return Err(format!(
                    "the page holds version {version}; {last} was acknowledged"
                ));
            }
            Ok(())
        },
    )
}

fn main() {
    show("a log that syncs every append", log_run(LogFlavor::Careful));
    show(
        "a log that never syncs the file",
        log_run(LogFlavor::NoFsync),
    );
    show(
        "a log that never syncs its directory",
        log_run(LogFlavor::NoDirSync),
    );
    show(
        "a value replaced by write, sync, rename, sync directory",
        cell_run(CellFlavor::Careful),
    );
    show(
        "a value replaced by rename before the data is synced",
        cell_run(CellFlavor::RenameBeforeDataSync),
    );
    show(
        "a page kept in two slots written in turn",
        page_run(PageFlavor::Careful),
    );
    show("a page overwritten in place", page_run(PageFlavor::InPlace));
}
