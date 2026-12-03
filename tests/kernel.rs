//! The kernel backend on a real device: a careful log passes and a log that
//! never syncs fails, on a real ext4 or XFS file system over dm-log-writes.
//!
//! Needs Linux, root (or passwordless `sudo`), the `dm-log-writes` module,
//! and a mount point it may use. Run by the CI job "Kernel backend":
//!
//! ```text
//! OUTAGE_KERNEL_WORK=/tmp/outage OUTAGE_KERNEL_MNT=/mnt/outage \
//!   cargo test --test kernel -- --ignored --test-threads=1 --nocapture
//! ```
//!
//! `OUTAGE_KERNEL_FS=xfs` selects XFS.

#![cfg(target_os = "linux")]
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::print_stderr)]

#[path = "../examples/toys/mod.rs"]
mod toys;

use std::path::{Path, PathBuf};

use outage::{
    Acks, Error, Outage,
    kernel::{FileSystem, Kernel},
};
use toys::{Log, LogFlavor};

fn kernel(name: &str) -> Kernel {
    let var =
        |v: &str| PathBuf::from(std::env::var_os(v).unwrap_or_else(|| panic!("{v} is not set")));
    let fs = match std::env::var("OUTAGE_KERNEL_FS").as_deref() {
        Ok("xfs") => FileSystem::Xfs,
        _ => FileSystem::Ext4,
    };
    Kernel::new(
        var("OUTAGE_KERNEL_WORK").join(name),
        var("OUTAGE_KERNEL_MNT"),
    )
    .file_system(fs)
    .size(512 << 20)
    .log_size(1 << 30)
    .subsets(16)
}

fn workload(flavor: LogFlavor) -> impl FnOnce(&Path, &mut Acks<u64>) -> std::io::Result<()> {
    move |dir, acks| {
        let mut log = Log::create(dir, flavor)?;
        for value in 1..=8u64 {
            log.append(value)?;
            acks.push(value);
        }
        Ok(())
    }
}

fn check(dir: &Path, acked: &[u64]) -> Result<(), String> {
    let found = Log::recover(dir).map_err(|e| format!("the log does not open: {e}"))?;
    match acked
        .iter()
        .zip(found.iter().chain(std::iter::repeat(&0)))
        .find(|(a, f)| a != f)
    {
        None => Ok(()),
        Some((want, _)) => Err(format!(
            "value {want} was acknowledged and is gone: found {found:?}"
        )),
    }
}

#[test]
#[ignore = "needs root and dm-log-writes"]
fn test_kernel_careful_log_passes() {
    let report = Outage::new()
        .kernel(kernel("careful"))
        .run(workload(LogFlavor::Careful), check)
        .unwrap();
    eprintln!("careful log: {report}");
    assert_eq!(report.acknowledgements, 8);
    assert!(report.states_checked >= 8, "{report}");
}

#[test]
#[ignore = "needs root and dm-log-writes"]
fn test_kernel_missing_fsync_is_caught() {
    let result = Outage::new()
        .kernel(kernel("no-fsync"))
        .run(workload(LogFlavor::NoFsync), check);
    let Err(Error::Failed(failure)) = result else {
        panic!("a log that never syncs passed on a real device: {result:?}");
    };
    eprintln!("{failure}");
    assert!(
        failure.message().contains("was acknowledged and is gone"),
        "{failure}"
    );
    assert!(
        failure.kept_at().is_some_and(Path::exists),
        "the failing image is kept"
    );
}

/// Not an assertion about the file system: prints what this kernel does with
/// a file whose directory is never synced. A file system that makes a new
/// file's name durable with the file's own sync passes here, where the
/// in-process strict rule fails.
#[test]
#[ignore = "needs root and dm-log-writes"]
fn test_kernel_missing_directory_sync_is_reported_either_way() {
    let result = Outage::new()
        .kernel(kernel("no-dir-sync"))
        .run(workload(LogFlavor::NoDirSync), check);
    match result {
        Ok(report) => eprintln!("no directory sync, this file system: passed, {report}"),
        Err(Error::Failed(failure)) => {
            eprintln!("no directory sync, this file system: failed\n{failure}")
        }
        Err(other) => panic!("the run did not reach a verdict: {other}"),
    }
}
