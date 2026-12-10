//! Runs outage against small stores that each carry one durability bug, and
//! prints what it reports for each.
//!
//! ```text
//! cargo run --example planted_bugs
//! ```

#![allow(clippy::print_stdout)]

mod toys;

use std::path::Path;

use outage::{Acks, Error, Model, Outage, Report, failpoint};
use toys::{CellFlavor, FoldFlavor, Log, LogFlavor, PageFlavor, ShelfFlavor, Spool, SpoolFlavor};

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
                if log.append(value).is_err() {
                    // The store refused: nothing more is acknowledged.
                    break;
                }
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

fn fold_run(flavor: FoldFlavor) -> Result<Report, Error> {
    outage::check(
        |dir: &Path, acks: &mut Acks<u64>| {
            let mut journal = toys::fold_create(dir)?;
            for index in 0..4u64 {
                toys::fold_append(&mut journal, index, index + 100)?;
                acks.push(index + 100);
            }
            std::io::Result::Ok(())
        },
        // Opening the store is its recovery, and recovery writes: outage
        // cuts those writes too.
        move |dir: &Path, acked: &[u64]| {
            let found = toys::fold_open(dir, flavor)
                .map_err(|e| format!("the store does not open: {e}"))?;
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

/// The log again, with the third append's sync failing once.
fn retry_run(flavor: LogFlavor) -> Result<Report, Error> {
    let mut scope = failpoint::scope();
    let _ = scope.arm(
        "outage.fs.sync",
        failpoint::When::Nth(4),
        failpoint::Action::Error(std::io::ErrorKind::Other),
    );
    log_run(flavor)
}

/// Two name changes in one directory, under the rule that keeps any of them.
fn shelf_run(flavor: ShelfFlavor) -> Result<Report, Error> {
    Outage::new().model(Model::unordered()).run(
        |dir: &Path, acks: &mut Acks<u64>| {
            for generation in 0..4u64 {
                toys::shelf_put(dir, generation, 100 + generation, flavor)?;
                acks.push(100 + generation);
            }
            std::io::Result::Ok(())
        },
        |dir: &Path, acked: &[u64]| {
            let last = acked.last().copied().unwrap_or(0);
            match toys::shelf_get(dir).map_err(|e| format!("the shelf does not open: {e}"))? {
                Some(value) if value == last || value == last + 1 => Ok(()),
                Some(value) => Err(format!("the shelf holds {value}; {last} was acknowledged")),
                None => Err(format!(
                    "value {last} was acknowledged and no generation is left"
                )),
            }
        },
    )
}

/// A log that is emptied and written again, where lost bytes can read as
/// what the file held before. Each acknowledgement lists what the spool may
/// hold from then on.
fn spool_run(flavor: SpoolFlavor) -> Result<Report, Error> {
    Outage::new().model(Model::strict().stale(true)).run(
        |dir: &Path, acks: &mut Acks<Vec<Vec<u64>>>| {
            let mut spool = Spool::create(dir, flavor)?;
            let mut held: Vec<u64> = Vec::new();
            for round in 0..2u64 {
                for value in 1..=3u64 {
                    let mut next = held.clone();
                    next.push(10 * round + value);
                    acks.push(vec![held.clone(), next.clone()]);
                    spool.append(10 * round + value)?;
                    held = next;
                    acks.push(vec![held.clone()]);
                }
                if round == 0 {
                    acks.push(vec![held.clone(), Vec::new()]);
                    spool.reset()?;
                    held.clear();
                    acks.push(vec![held.clone()]);
                }
            }
            std::io::Result::Ok(())
        },
        |dir: &Path, acked: &[Vec<Vec<u64>>]| {
            let found = Spool::recover(dir).map_err(|e| format!("the spool does not open: {e}"))?;
            match acked.last() {
                Some(allowed) if !allowed.contains(&found) => Err(format!(
                    "the spool holds {found:?}; it may hold {allowed:?}"
                )),
                _ => Ok(()),
            }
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
    show(
        "a journal folded into a data file at open, data synced first",
        fold_run(FoldFlavor::Careful),
    );
    show(
        "a journal emptied at open before the rebuilt data is synced",
        fold_run(FoldFlavor::TruncatesBeforeSync),
    );
    show(
        "a log that stops when a sync fails",
        retry_run(LogFlavor::Careful),
    );
    show(
        "a log that ignores a failed sync",
        retry_run(LogFlavor::IgnoresSyncError),
    );
    show(
        "a log that syncs again when a sync fails",
        retry_run(LogFlavor::RetriesSync),
    );
    show(
        "a new generation whose name is synced before the old one is removed",
        shelf_run(ShelfFlavor::Careful),
    );
    show(
        "a new generation and the removal of the old one under one directory sync",
        shelf_run(ShelfFlavor::OneDirSync),
    );
    show(
        "a log emptied by putting a new file in its place",
        spool_run(SpoolFlavor::Careful),
    );
    show(
        "a log emptied by cutting it and writing it again",
        spool_run(SpoolFlavor::CutsAndRewrites),
    );
}
