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
use crate::common::{Mode, RECORDS, Verdict, drive, payload, text};

pub const TARGET: Target = Target {
    id: "page-db",
    name: "page-db",
    packages: &["page-db"],
    also: None,
    known: None,
    durable_by: "`PageFile::write_page`, then `PageFile::sync()` (direct I/O, 4,096-byte pages)",
    run,
};

fn run(mode: &Mode) -> Verdict {
    drive(mode, workload, check)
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
