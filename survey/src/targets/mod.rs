//! The crates surveyed. Each target is one workload and one check:
//!
//! - the workload writes `RECORDS` records, one at a time, makes each
//!   durable the way that crate's documentation says a write is made
//!   durable, and acknowledges it;
//! - the check reopens the store on a crash state, reads everything back,
//!   and hands it to `common::judge`.

mod emdb;
mod fjall;
mod lsm_db;
mod okaywal;
mod page_db;
mod redb;
mod sled;
mod sqlite;
mod wal_db;

use crate::common::{Mode, Verdict};

/// One row of the table.
pub struct Target {
    /// What the command line calls it.
    pub id: &'static str,
    /// What the table calls it.
    pub name: &'static str,
    /// The packages whose locked versions the table prints.
    pub packages: &'static [&'static str],
    /// A version the lock file does not hold (the SQLite library's).
    pub also: Option<fn() -> String>,
    /// Set when docs/SURVEY.md already says this target fails, and why: the
    /// run then expects the failure and prints it.
    pub known: Option<&'static str>,
    /// The call after which the workload acknowledges a record.
    pub durable_by: &'static str,
    pub run: fn(&Mode) -> Verdict,
}

pub const TARGETS: &[Target] = &[
    redb::TARGET,
    sled::TARGET,
    fjall::TARGET,
    okaywal::TARGET,
    sqlite::ROLLBACK,
    sqlite::WAL,
    wal_db::TARGET,
    lsm_db::TARGET,
    page_db::TARGET,
    emdb::TARGET,
];
