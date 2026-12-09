//! page-db: one page per record, written and then made durable with
//! `PageFile::sync`.
//!
//! page-db is the layer under a storage engine, and promises less than one:
//! a page is durable once a `sync` after its write returns, and a page that
//! was being written when the power went may read back as damaged, which
//! `read_page` reports. It does not repair it. So the rule here is its own:
//! every acknowledged page reads back unchanged; the page that was being
//! written may be whole, damaged or absent; no page reads back with bytes
//! that were never written to it.

use std::path::Path;

use page_db::{DEFAULT_PAGE_SIZE, PageFile, PageFileOptions, PageId};

use super::Target;
use crate::common::{Load, Mode, RECORDS, Verdict, drive, payload, text};

pub const TARGET: Target = Target {
    id: "page-db",
    name: "page-db",
    packages: &["page-db"],
    also: None,
    known: None,
    durable_by: "`PageFile::write_page`, then `PageFile::sync()` (direct I/O, 4,096-byte pages)",
    run,
};

fn run(mode: &Mode, load: Load) -> Verdict {
    match load {
        Load::Plain => drive(mode, load, workload, check),
        Load::Churn => drive(mode, load, rewrite, rewritten),
    }
}

/// Pages the larger workload writes to, over and over.
const PAGES: u64 = 12;

/// The page step `n` of the larger workload rewrites.
fn page_for(n: u64) -> PageId {
    PageId::new(n % PAGES + 1)
}

/// What step `n` of the larger workload puts in its page.
fn stamp(n: u64, len: usize) -> Vec<u8> {
    Load::Churn.bytes(n).into_iter().cycle().take(len).collect()
}

/// The larger workload: the same pages rewritten in place, a sync after
/// each.
fn rewrite(dir: &Path, ack: &mut dyn FnMut(u64)) -> Result<(), String> {
    let file = open(dir).map_err(text)?;
    for n in 0..Load::Churn.len() {
        let mut page = file.allocate_page();
        let len = page.payload().len();
        page.payload_mut().copy_from_slice(&stamp(n, len));
        file.write_page(page_for(n), &mut page).map_err(text)?;
        file.sync().map_err(text)?;
        ack(n);
    }
    Ok(())
}

/// Every page holds what the last acknowledged step that wrote it put
/// there. The page of the step that was running may hold that step's bytes
/// instead, or read as damaged. A page nothing acknowledged has written may
/// be absent.
fn rewritten(dir: &Path, acked: usize) -> Result<(), String> {
    let file = open(dir).map_err(|e| format!("the page file does not open: {e}"))?;
    let acked = acked as u64;
    for p in 0..PAGES {
        let id = PageId::new(p + 1);
        // The last acknowledged step that wrote this page, and the step
        // that was running if this is its page.
        let last = (0..acked).rev().find(|n| n % PAGES == p);
        let running = (acked < Load::Churn.len() && acked % PAGES == p).then_some(acked);
        match file.read_page(id) {
            Ok(page) => {
                let holds = |n: u64| page.payload() == stamp(n, page.payload().len());
                if last.is_some_and(holds) || running.is_some_and(holds) {
                    continue;
                }
                return Err(match (0..Load::Churn.len()).find(|n| holds(*n)) {
                    Some(n) => format!(
                        "page {} holds what step {n} wrote; {acked} steps were acknowledged \
                         and the last of them to write it was step {last:?}",
                        p + 1
                    ),
                    None => format!(
                        "page {} reads back without an error and with bytes that were never \
                         written to it",
                        p + 1
                    ),
                });
            }
            Err(_) if running.is_some() || last.is_none() => {}
            Err(e) => {
                return Err(format!(
                    "step {last:?} wrote page {} and was acknowledged, and the page does not \
                     read: {e}",
                    p + 1
                ));
            }
        }
    }
    Ok(())
}

fn open(dir: &Path) -> page_db::PageResult<PageFile> {
    PageFileOptions::new()
        .page_size(DEFAULT_PAGE_SIZE)
        .open(dir.join("survey.pages"))
}

/// What record `i` puts in its page: the record's bytes, repeated to fill
/// the page's payload.
fn fill(i: u64, len: usize) -> Vec<u8> {
    payload(i).into_iter().cycle().take(len).collect()
}

/// Record `i` lives in page `i + 1`.
fn page_of(i: u64) -> PageId {
    PageId::new(i + 1)
}

fn workload(dir: &Path, ack: &mut dyn FnMut(u64)) -> Result<(), String> {
    let file = open(dir).map_err(text)?;
    for i in 0..RECORDS {
        let mut page = file.allocate_page();
        let len = page.payload().len();
        page.payload_mut().copy_from_slice(&fill(i, len));
        file.write_page(page_of(i), &mut page).map_err(text)?;
        file.sync().map_err(text)?;
        ack(i);
    }
    Ok(())
}

fn check(dir: &Path, acked: usize) -> Result<(), String> {
    let file = open(dir).map_err(|e| format!("the page file does not open: {e}"))?;
    for i in 0..RECORDS {
        match file.read_page(page_of(i)) {
            Ok(page) if page.payload() == fill(i, page.payload().len()) => {
                if i as usize > acked {
                    return Err(format!(
                        "page {} holds record {i}, which had not been started",
                        i + 1
                    ));
                }
            }
            Ok(_) => {
                return Err(format!(
                    "page {} reads back without an error and with bytes that were never written to it",
                    i + 1
                ));
            }
            Err(e) if (i as usize) < acked => {
                return Err(format!(
                    "record {i} was acknowledged and its page does not read: {e}"
                ));
            }
            // Not acknowledged: absent or damaged is allowed, and reported
            // by `read_page` as an error.
            Err(_) => {}
        }
    }
    Ok(())
}
