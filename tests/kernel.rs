//! The kernel backend on a real device, on a real ext4 or XFS file system
//! over dm-log-writes: the careful toy stores pass, and each planted bug is
//! caught by the part of the backend that is there for it (a lost write, a
//! torn write, a device that fails, a second crash during recovery).
//!
//! Needs Linux, root (or passwordless `sudo`), the `dm-log-writes` and
//! `dm-flakey` modules, and a mount point it may use. Run by the CI job
//! "Kernel backend":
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
    Acks, Budget, Error, Failure, Outage,
    kernel::{Fault, FileSystem, Kernel},
};
use toys::{FoldFlavor, Log, LogFlavor, PageFlavor};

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

/// The backend's own setup is on the device before the workload starts. A
/// workload that acknowledges before it has made anything durable gets a
/// first crash state with nothing of its own in it, and that state is still
/// the directory the workload was given: the caller's, so a check can make
/// its store there.
#[test]
#[ignore = "needs root and dm-log-writes"]
fn test_kernel_every_state_is_a_directory_the_check_can_write_to() {
    use std::os::unix::fs::MetadataExt;
    let report = Outage::new()
        .kernel(kernel("setup"))
        .run(
            |dir, acks: &mut Acks<u64>| {
                acks.push(0);
                std::fs::write(dir.join("unsynced"), b"never synced")?;
                acks.push(0);
                Ok::<(), std::io::Error>(())
            },
            |dir, _acked| {
                let (owner, me) = match (std::fs::metadata(dir), std::fs::metadata("/proc/self")) {
                    (Ok(dir), Ok(me)) => (dir.uid(), me.uid()),
                    (dir, me) => return Err(format!("no metadata: {dir:?}, {me:?}")),
                };
                if owner != me {
                    return Err(format!(
                        "the directory belongs to user {owner} and the check runs as user {me}"
                    ));
                }
                std::fs::write(dir.join("probe"), b"made by the check")
                    .map_err(|e| format!("the check cannot make a file in the directory: {e}"))
            },
        )
        .unwrap();
    eprintln!("the directory in every state: {report}");
    assert_eq!(report.acknowledgements, 2);
    assert!(report.states_checked >= 2, "{report}");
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

fn failed(what: &str, result: Result<outage::Report, Error>) -> Box<Failure> {
    match result {
        Err(Error::Failed(failure)) => {
            eprintln!("{what}:\n{failure}");
            failure
        }
        other => panic!("{what}: expected a failing crash state, got {other:?}"),
    }
}

// ----- torn writes --------------------------------------------------------------------

fn page_workload(flavor: PageFlavor) -> impl FnOnce(&Path, &mut Acks<u64>) -> std::io::Result<()> {
    move |dir, acks| {
        toys::page_create(dir)?;
        acks.push(0);
        for version in 1..=4u64 {
            toys::page_put(dir, version, flavor)?;
            acks.push(version);
        }
        Ok(())
    }
}

fn page_check(flavor: PageFlavor) -> impl Fn(&Path, &[u64]) -> Result<(), String> {
    move |dir, acked| {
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
    }
}

#[test]
#[ignore = "needs root and dm-log-writes"]
fn test_kernel_page_kept_in_two_slots_passes_with_torn_writes() {
    let report = Outage::new()
        .kernel(kernel("page-careful").block(512))
        .run(
            page_workload(PageFlavor::Careful),
            page_check(PageFlavor::Careful),
        )
        .unwrap();
    eprintln!("page in two slots: {report}");
    assert_eq!(report.acknowledgements, 5);
}

/// The page is 1024 bytes. The file system writes it inside one 4096-byte
/// block, and here the device takes that write 512 bytes at a time.
#[test]
#[ignore = "needs root and dm-log-writes"]
fn test_kernel_page_overwritten_in_place_is_caught_by_a_torn_write() {
    let failure = failed(
        "page overwritten in place",
        Outage::new()
            .kernel(kernel("page-in-place").block(512))
            .run(
                page_workload(PageFlavor::InPlace),
                page_check(PageFlavor::InPlace),
            ),
    );
    assert!(
        failure.message().contains("parts of two versions"),
        "{failure}"
    );
    assert!(
        failure.lost().iter().any(|l| l.contains("was torn")),
        "{failure}"
    );
    assert!(failure.kept_at().is_some_and(Path::exists));
}

/// On a device that takes 4096 bytes whole, which is the default, there is
/// nothing to tear in a page that lies inside one block, and the same store
/// passes: the finding above is about the tear and nothing else.
#[test]
#[ignore = "needs root and dm-log-writes"]
fn test_kernel_page_overwritten_in_place_passes_when_the_device_block_is_4096() {
    let report = Outage::new()
        .kernel(kernel("page-in-place-4096"))
        .run(
            page_workload(PageFlavor::InPlace),
            page_check(PageFlavor::InPlace),
        )
        .unwrap();
    eprintln!("page overwritten in place, 4096-byte device blocks: {report}");
    // And with tears off.
    let report = Outage::new()
        .kernel(kernel("page-in-place-whole").tears(0))
        .run(
            page_workload(PageFlavor::InPlace),
            page_check(PageFlavor::InPlace),
        )
        .unwrap();
    eprintln!("page overwritten in place, no tears: {report}");
}

// ----- a device that fails -------------------------------------------------------------

#[test]
#[ignore = "needs root, dm-log-writes and dm-flakey"]
fn test_kernel_careful_log_stops_when_the_device_fails() {
    for fault in [Fault::writes(4), Fault::everything(4)] {
        let report = Outage::new()
            .kernel(kernel("fault-careful").fault(fault))
            .run(workload(LogFlavor::Careful), check)
            .unwrap();
        eprintln!("careful log, {fault:?}: {report}");
        // Four values were acknowledged before the device failed, and the
        // log acknowledged nothing after.
        assert_eq!(report.acknowledgements, 4, "{fault:?}: {report}");
        assert!(report.states_checked >= 1, "{report}");
    }
}

#[test]
#[ignore = "needs root, dm-log-writes and dm-flakey"]
fn test_kernel_ignored_sync_error_is_caught_when_the_device_fails() {
    let failure = failed(
        "a log that ignores a failed sync",
        Outage::new()
            .kernel(kernel("fault-ignored").fault(Fault::writes(4)))
            .run(workload(LogFlavor::IgnoresSyncError), check),
    );
    assert!(
        failure
            .message()
            .contains("value 5 was acknowledged and is gone"),
        "{failure}"
    );
    assert!(
        failure.to_string().contains("the device failed"),
        "{failure}"
    );
}

#[test]
#[ignore = "needs root and dm-log-writes"]
fn test_kernel_a_fault_the_workload_never_reaches_is_an_error() {
    let result = Outage::new()
        .kernel(kernel("fault-late").fault(Fault::writes(100)))
        .run(workload(LogFlavor::Careful), check);
    match result {
        Err(Error::Io(e)) => assert!(e.to_string().contains("pushed 8"), "{e}"),
        other => panic!("expected an error about the fault, got {other:?}"),
    }
}

/// Not an assertion about the kernel: prints what this one does when a sync
/// fails, the device comes back, and the program syncs again. Linux marks
/// the pages of a failed writeback clean, so the second sync can succeed
/// with nothing on the device; a store that believes it has lost data.
#[test]
#[ignore = "needs root, dm-log-writes and dm-flakey"]
fn test_kernel_a_sync_tried_again_after_the_device_is_back_is_reported_either_way() {
    use std::io::{Seek, SeekFrom, Write};

    let workload = |dir: &Path, acks: &mut Acks<u8>| -> std::io::Result<()> {
        // One block, durable, then overwritten in place: no length changes,
        // so the file system's journal has no part in the second write.
        let mut file = std::fs::File::create(dir.join("cell"))?;
        file.write_all(&[1u8; 4096])?;
        file.sync_all()?;
        std::fs::File::open(dir)?.sync_all()?;
        acks.push(1);
        // The device fails here.
        let _ = file.seek(SeekFrom::Start(0))?;
        file.write_all(&[2u8; 4096])?;
        eprintln!("the sync on the failed device: {:?}", file.sync_data());
        // Nothing new is acknowledged; the device works again from here.
        acks.push(1);
        let again = file.sync_data();
        eprintln!("the same sync again, the device back: {again:?}");
        if again.is_ok() {
            acks.push(2);
        }
        Ok(())
    };
    let check = |dir: &Path, acked: &[u8]| -> Result<(), String> {
        let last = acked.last().copied().unwrap_or(1);
        let bytes = std::fs::read(dir.join("cell")).map_err(|e| e.to_string())?;
        let found = bytes.first().copied().unwrap_or(0);
        if bytes.len() != 4096 || bytes.iter().any(|b| *b != found) {
            return Err("the block holds parts of two values".to_owned());
        }
        // The value in flight may be there before it is acknowledged.
        if found == last || (last == 1 && found == 2) {
            Ok(())
        } else {
            Err(format!(
                "value {last} was acknowledged and the block holds {found}"
            ))
        }
    };
    let result = Outage::new()
        .kernel(kernel("fault-retry").fault(Fault::writes(1).until(2)))
        .run(workload, check);
    match result {
        Ok(report) => eprintln!("a sync tried again, this kernel: passed, {report}"),
        Err(Error::Failed(failure)) => {
            eprintln!("a sync tried again, this kernel: failed\n{failure}")
        }
        Err(other) => panic!("the run did not reach a verdict: {other}"),
    }
}

// ----- a second crash, during recovery -----------------------------------------------------

fn fold_workload() -> impl FnOnce(&Path, &mut Acks<u64>) -> std::io::Result<()> {
    |dir, acks| {
        let mut journal = toys::fold_create(dir)?;
        for index in 0..4u64 {
            toys::fold_append(&mut journal, index, index + 100)?;
            acks.push(index + 100);
        }
        Ok(())
    }
}

fn fold_check(flavor: FoldFlavor) -> impl Fn(&Path, &[u64]) -> Result<(), String> {
    move |dir, acked| {
        let found =
            toys::fold_open(dir, flavor).map_err(|e| format!("the store does not open: {e}"))?;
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
}

#[test]
#[ignore = "needs root and dm-log-writes"]
fn test_kernel_careful_recovery_passes_every_second_crash() {
    let report = Outage::new()
        .kernel(kernel("fold-careful"))
        .recovery(Budget::new(16, 4_000))
        .run(fold_workload(), fold_check(FoldFlavor::Careful))
        .unwrap();
    eprintln!("careful recovery: {report}");
    assert!(report.recovery_states_checked > 0, "{report}");
    assert!(report.recovery_crash_points > 0, "{report}");
}

/// Recovery empties its journal before the rebuilt data file is synced.
/// Nothing is wrong while it runs to its end, so every state of the
/// workload passes; a power cut during recovery leaves the empty journal
/// and not the data.
#[test]
#[ignore = "needs root and dm-log-writes"]
fn test_kernel_recovery_that_empties_its_journal_first_is_caught_by_a_second_crash() {
    let once = Outage::new()
        .kernel(kernel("fold-once"))
        .without_recovery_crashes()
        .run(fold_workload(), fold_check(FoldFlavor::TruncatesBeforeSync))
        .unwrap();
    eprintln!("recovery never cut: {once}");
    assert_eq!(once.recovery_states_checked, 0);
    let failure = failed(
        "recovery that empties its journal first",
        Outage::new()
            .kernel(kernel("fold-twice"))
            .recovery(Budget::new(16, 4_000))
            .run(fold_workload(), fold_check(FoldFlavor::TruncatesBeforeSync)),
    );
    assert!(
        failure.message().contains("was acknowledged and is gone"),
        "{failure}"
    );
    let second = failure
        .recovery_crash()
        .expect("the failure needs the second crash");
    assert!(second.operations() > 0, "{failure}");
    assert!(failure.kept_at().is_some_and(Path::exists));
}
