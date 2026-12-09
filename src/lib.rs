//! # outage
//!
//! A crash-consistency test kit for storage code.
//!
//! A store says "this is durable" and returns. Whether that is true depends
//! on which writes it synced, in which order, and whether it synced the
//! directory after a rename; a mistake there passes every ordinary test and
//! loses data at the first power cut. outage records what a workload does to
//! the disk, builds the states a power cut could leave behind, and runs the
//! store's own recovery on each one.
//!
//! The test supplies two closures. The **workload** drives the store and
//! pushes an acknowledgement each time the store reports something durable.
//! The **check** reopens the store on a crash state and verifies the
//! acknowledgements pushed before the crash. One rule is checked: what was
//! acknowledged before the crash is still there and intact.
//!
//! ```
//! use std::io::Write;
//! use outage::fs;
//!
//! // A log that appends a record, syncs the file, and only then reports it.
//! let report = outage::check(
//!     |dir, acks| {
//!         let mut log = fs::File::create(dir.join("log"))?;
//!         fs::File::open(dir)?.sync_all()?; // make the new name durable
//!         for record in 1u8..=4 {
//!             log.write_all(&[record; 8])?;
//!             log.sync_data()?;
//!             acks.push(record);
//!         }
//!         std::io::Result::Ok(())
//!     },
//!     |dir, acked: &[u8]| {
//!         let bytes = fs::read(dir.join("log")).map_err(|e| e.to_string())?;
//!         for record in acked {
//!             let at = (usize::from(*record) - 1) * 8;
//!             if bytes.get(at..at + 8) != Some(&[*record; 8][..]) {
//!                 return Err(format!("record {record} is gone"));
//!             }
//!         }
//!         Ok(())
//!     },
//! )
//! .unwrap();
//! assert!(report.states_checked > 0);
//! ```
//!
//! Remove the `sync_data` and the same test fails with a report naming the
//! crash point and the write that was lost.
//!
//! A store's recovery often writes: it cuts a torn tail off, rebuilds an
//! index, empties a journal. Those writes can be interrupted too. When the
//! check passes on a crash state and wrote to the disk while doing so,
//! outage cuts those writes the same way and runs the check again on each
//! state a second crash could leave ([`Outage::recovery`]).
//!
//! # Two backends
//!
//! - **In process** (the default, every platform, no privileges). The code
//!   under test does its file operations through [`fs`], which has the shape
//!   of `std::fs`. The disk is simulated in memory under an explicit set of
//!   rules ([`Model`]).
//! - **Kernel** ([`kernel`], Linux, needs root). A real ext4 or XFS file
//!   system on a `dm-log-writes` device; nothing in the code under test is
//!   replaced.
//!
//! Where neither can build the crash states (a test written for the kernel
//! backend, on a machine that is not Linux), [`dry_run`] runs the same
//! workload and check once with no crash, to show that they agree.
//!
//! # Plugging in
//!
//! outage is not a dependency of a release build. A crate swaps one import
//! under a cfg that only its crash tests set:
//!
//! ```ignore
//! #[cfg(not(outage))]
//! use std::fs;
//! #[cfg(outage)]
//! use outage::fs;
//! ```
//!
//! ```toml
//! [target.'cfg(outage)'.dependencies]
//! outage = "0.4"
//!
//! [lints.rust]
//! unexpected_cfgs = { level = "warn", check-cfg = ['cfg(outage)'] }
//! ```
//!
//! and the crash tests run with `RUSTFLAGS="--cfg outage" cargo test`.
//! Without the flag the crate compiles its `std::fs` calls as before and
//! outage is not built.
//!
//! # The in-process rules
//!
//! Every recorded operation takes effect at once for the running code and
//! stays *pending* until a sync covers it. A crash can happen between any
//! two recorded operations, and then:
//!
//! - **Blocks.** A file is a sequence of blocks ([`Model::block`], 512 bytes
//!   by default). Each block independently keeps the first few of the
//!   pending operations that touch it: none, all, or any prefix. So a write
//!   can be lost, a write over several blocks can be torn between any of
//!   them, and a later write can survive where an earlier one to other
//!   blocks did not. A block never has a later write without the earlier
//!   writes to that same block, because no cache writes a block back that
//!   way.
//! - **Length.** A file's length is what it was after some prefix of its
//!   pending operations, chosen apart from its blocks. Bytes inside the
//!   length that no surviving write covers read as zero.
//! - **File sync.** `sync_all` and `sync_data` make that file's bytes and
//!   length durable, and nothing else.
//! - **Names.** Under [`Names::Strict`] a create, rename or removal is
//!   durable only when its directory is synced, and a file whose name did
//!   not survive is gone whatever was synced through its handle. A rename is
//!   one change: the old arrangement or the new one. [`Names::Ordered`] is
//!   the weaker rule of a file system that journals names in order.
//! - **Recovery.** The check's own operations on a crash state follow the
//!   same rules, with that state as the durable disk: a second crash can
//!   come after any of them.
//!
//! # What outage does not tell you
//!
//! - Whether a drive honours a flush. A device that acknowledges a flush and
//!   loses the data is found only by cutting real power.
//! - Anything about I/O that bypasses [`fs`] in the in-process backend:
//!   memory maps, `io_uring`, IOCP, direct I/O through raw handles, another
//!   process. Use the kernel backend for those.
//! - What a particular file system does. The in-process rules are an
//!   abstract model, and the strict name rule promises less than many file
//!   systems deliver. The kernel backend shows what one kernel and one file
//!   system really did.
//! - Bit rot, misdirected writes, tears inside a block, stale bytes in a
//!   grown file, hard links, permissions and locks.
//! - More than one crash during recovery. The in-process backend cuts the
//!   check's own writes once ([`Outage::recovery`]); the recovery after that
//!   second crash runs to its end. The kernel backend runs the check once
//!   per state.
//!
//! A workload that writes from several threads records the order the disk
//! saw, which can differ from run to run; the states of one recorded order
//! are reproducible from the seed.

#![cfg_attr(docsrs, feature(doc_cfg))]
#![forbid(unsafe_code)]
#![deny(warnings)]
#![deny(missing_docs)]
#![deny(unused_must_use)]
#![deny(unused_results)]
#![deny(clippy::unwrap_used)]
#![deny(clippy::expect_used)]
#![deny(clippy::todo)]
#![deny(clippy::unimplemented)]
#![deny(clippy::print_stdout)]
#![deny(clippy::print_stderr)]
#![deny(clippy::dbg_macro)]
#![deny(clippy::unreachable)]
#![cfg_attr(test, allow(clippy::unwrap_used, clippy::expect_used, unused_results))]

mod bytes;
mod disk;
mod explore;
pub mod failpoint;
pub mod fs;
pub mod kernel;
mod model;
mod rng;
mod run;

pub use model::{Model, Names};
pub use run::{
    Acks, Budget, Error, Failure, Image, Outage, RecoveryCrash, Replay, Report, check, dry_run,
};

/// The crate's version.
///
/// # Examples
///
/// ```
/// // Major, minor and patch, as in `Cargo.toml`.
/// let numbers: Vec<&str> = outage::VERSION.split('.').collect();
/// assert!(numbers.len() >= 3);
/// assert!(numbers[0].parse::<u32>().is_ok());
/// ```
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
