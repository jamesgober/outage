//! Stores with one planted durability bug each: outage must catch every one
//! and must pass the careful version of the same store.

#![allow(clippy::unwrap_used, clippy::expect_used)]

#[path = "../examples/toys/mod.rs"]
mod toys;

use std::path::Path;

use outage::{Acks, Budget, Error, Failure, Model, Outage, Report, failpoint};
use toys::{CellFlavor, FoldFlavor, Log, LogFlavor, PageFlavor, ShelfFlavor, Spool, SpoolFlavor};

fn failed(result: Result<Report, Error>) -> Box<Failure> {
    match result {
        Err(Error::Failed(failure)) => failure,
        Ok(report) => panic!("the planted bug was not caught: {report}"),
        Err(other) => panic!("the run did not reach a verdict: {other}"),
    }
}

// ----- the log ------------------------------------------------------------------------

fn log_workload(flavor: LogFlavor) -> impl FnOnce(&Path, &mut Acks<u64>) -> std::io::Result<()> {
    move |dir, acks| {
        let mut log = Log::create(dir, flavor)?;
        for value in 1..=6u64 {
            if log.append(value).is_err() {
                // The store refused: nothing more is acknowledged.
                break;
            }
            acks.push(value);
        }
        Ok(())
    }
}

/// Every acknowledged value is in the recovered log, in order from the start.
fn log_check(dir: &Path, acked: &[u64]) -> Result<(), String> {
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
fn test_careful_log_passes_every_state() {
    let report = Outage::new()
        .budget(Budget::exhaustive())
        .run(log_workload(LogFlavor::Careful), log_check)
        .unwrap();
    assert!(report.exhaustive);
    assert_eq!(report.acknowledgements, 6);
    assert!(report.states_checked >= 6, "{report}");
}

#[test]
fn test_missing_fsync_is_caught() {
    let failure = failed(outage::check(log_workload(LogFlavor::NoFsync), log_check));
    assert!(
        failure
            .message()
            .contains("value 1 was acknowledged and is gone"),
        "{failure}"
    );
    assert_eq!(
        failure.acknowledged(),
        1,
        "caught at the first acknowledgement"
    );
    // Reduced to the one loss that matters: the unsynced write.
    assert_eq!(failure.lost().len(), 1, "{failure}");
    assert!(failure.lost()[0].contains("write log @0 +16"), "{failure}");
    assert!(
        failure.lost()[0].contains("did not reach the disk"),
        "{failure}"
    );
    // The failing disk, reduced: the file kept its new length and none of
    // the bytes, so the record reads as zeroes.
    assert_eq!(failure.image().unwrap().read("log"), Some(vec![0u8; 16]));
}

#[test]
fn test_missing_directory_sync_is_caught_under_the_strict_rule() {
    let failure = failed(outage::check(log_workload(LogFlavor::NoDirSync), log_check));
    assert!(
        failure.message().contains("the log does not open"),
        "{failure}"
    );
    assert_eq!(failure.lost().len(), 1, "{failure}");
    assert!(failure.lost()[0].contains("create log"), "{failure}");
    assert!(
        failure.lost()[0].contains("name change did not reach the disk"),
        "{failure}"
    );
    assert!(
        failure.image().unwrap().entries().is_empty(),
        "the disk is empty"
    );
}

#[test]
fn test_missing_directory_sync_passes_under_the_ordered_rule() {
    // A file system that commits names with every sync hides this bug: the
    // ordered rule says so, and that is the difference between the two.
    let report = Outage::new()
        .model(Model::ordered())
        .run(log_workload(LogFlavor::NoDirSync), log_check)
        .unwrap();
    assert!(report.states_checked > 0);
}

#[test]
fn test_ignored_sync_error_is_caught_with_a_failpoint() {
    let arm = || {
        let mut scope = failpoint::scope();
        let _ = scope.arm(
            "outage.fs.sync",
            failpoint::When::From(4),
            failpoint::Action::Error(std::io::ErrorKind::Other),
        );
        scope
    };
    // The careful log stops acknowledging when its sync fails.
    let scope = arm();
    let report = outage::check(log_workload(LogFlavor::Careful), log_check).unwrap();
    // The create's sync and two appends succeed; the third append's fails.
    assert_eq!(report.acknowledgements, 2);
    drop(scope);
    // The careless one acknowledges writes whose sync failed.
    let scope = arm();
    let failure = failed(outage::check(
        log_workload(LogFlavor::IgnoresSyncError),
        log_check,
    ));
    assert!(
        failure
            .message()
            .contains("value 3 was acknowledged and is gone"),
        "{failure}"
    );
    assert!(scope.hits("outage.fs.sync") >= 4);
}

/// The fourth sync of the run fails once: the create's sync and two appends
/// succeed, the third append's sync fails, and the same sync tried again
/// succeeds.
fn one_failed_sync() -> failpoint::Scope {
    let mut scope = failpoint::scope();
    let _ = scope.arm(
        "outage.fs.sync",
        failpoint::When::Nth(4),
        failpoint::Action::Error(std::io::ErrorKind::Other),
    );
    scope
}

#[test]
fn test_a_sync_tried_again_after_it_failed_is_caught() {
    let scope = one_failed_sync();
    let failure = failed(outage::check(
        log_workload(LogFlavor::RetriesSync),
        log_check,
    ));
    assert_eq!(scope.hits("outage.fs.sync"), 5 + 3);
    assert!(
        failure
            .message()
            .contains("value 3 was acknowledged and is gone: found [1, 2]"),
        "{failure}"
    );
    // The loss is what the failed sync dropped, and the report says so.
    assert_eq!(failure.lost().len(), 1, "{failure}");
    assert!(failure.lost()[0].contains("which FAILED"), "{failure}");
    assert!(
        failure.lost()[0].contains("not all of what it was to write reached the disk"),
        "{failure}"
    );
    assert!(
        failure.to_string().contains("dropped by the failed sync"),
        "{failure}"
    );
}

#[test]
fn test_a_sync_tried_again_passes_where_a_failed_sync_keeps_the_writes() {
    let _scope = one_failed_sync();
    let report = Outage::new()
        .model(Model::strict().failed_sync_drops(false))
        .budget(Budget::exhaustive())
        .run(log_workload(LogFlavor::RetriesSync), log_check)
        .unwrap();
    assert_eq!(report.acknowledgements, 6);
    assert!(report.exhaustive);
}

#[test]
fn test_the_careful_log_stops_at_a_failed_sync_under_either_rule() {
    for drops in [true, false] {
        let _scope = one_failed_sync();
        let report = Outage::new()
            .model(Model::strict().failed_sync_drops(drops))
            .budget(Budget::exhaustive())
            .run(log_workload(LogFlavor::Careful), log_check)
            .unwrap();
        assert_eq!(report.acknowledgements, 2);
    }
}

// ----- the cell -----------------------------------------------------------------------

fn cell_workload(flavor: CellFlavor) -> impl FnOnce(&Path, &mut Acks<u64>) -> std::io::Result<()> {
    move |dir, acks| {
        for value in 1..=4u64 {
            toys::cell_put(dir, value, flavor)?;
            acks.push(value);
        }
        Ok(())
    }
}

/// The cell holds the last acknowledged value, or the next one if its
/// replacement had already become durable.
fn cell_check(dir: &Path, acked: &[u64]) -> Result<(), String> {
    let last = acked.last().copied().unwrap_or(0);
    match toys::cell_get(dir) {
        Ok(value) if value == last || value == last + 1 => Ok(()),
        Ok(value) => Err(format!("the cell holds {value}; {last} was acknowledged")),
        Err(e) => Err(format!(
            "the cell is unreadable ({e}); {last} was acknowledged"
        )),
    }
}

#[test]
fn test_careful_cell_passes_every_state() {
    let report = Outage::new()
        .budget(Budget::exhaustive())
        .run(cell_workload(CellFlavor::Careful), cell_check)
        .unwrap();
    assert!(report.exhaustive, "{report}");
}

#[test]
fn test_rename_before_data_sync_is_caught() {
    let failure = failed(outage::check(
        cell_workload(CellFlavor::RenameBeforeDataSync),
        cell_check,
    ));
    // Value 1 was acknowledged; the crash comes while value 2 is replacing it.
    assert_eq!(failure.acknowledged(), 1, "{failure}");
    assert!(failure.message().contains("unreadable"), "{failure}");
    assert!(
        failure.message().contains("1 was acknowledged"),
        "{failure}"
    );
    // The name moved durably; the bytes behind it did not.
    assert!(
        failure.lost().iter().any(|l| l.contains("write cell.tmp")),
        "{failure}"
    );
    assert!(
        failure.lost().iter().all(|l| !l.contains("rename")),
        "{failure}"
    );
    let text = failure.to_string();
    assert!(text.contains("rename cell.tmp to cell"), "{text}");
}

// ----- the page -----------------------------------------------------------------------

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
fn test_careful_page_passes_every_state() {
    let report = Outage::new()
        .budget(Budget::exhaustive())
        .run(
            page_workload(PageFlavor::Careful),
            page_check(PageFlavor::Careful),
        )
        .unwrap();
    assert!(report.exhaustive, "{report}");
}

#[test]
fn test_torn_header_is_caught() {
    let failure = failed(outage::check(
        page_workload(PageFlavor::InPlace),
        page_check(PageFlavor::InPlace),
    ));
    assert!(
        failure.message().contains("parts of two versions"),
        "{failure}"
    );
    assert!(
        failure
            .lost()
            .iter()
            .any(|l| l.contains("torn: 1 of its 2 blocks")),
        "{failure}"
    );
}

#[test]
fn test_torn_header_needs_a_tear_to_be_seen() {
    // With blocks as large as the page, a page write is all or nothing and
    // the in-place store is safe under the model: the finding above is about
    // tearing, not about anything else the store does.
    let report = Outage::new()
        .model(Model::strict().block(toys::PAGE as u64))
        .budget(Budget::exhaustive())
        .run(
            page_workload(PageFlavor::InPlace),
            page_check(PageFlavor::InPlace),
        )
        .unwrap();
    assert!(report.exhaustive);
}

// ----- the journal folded at open: a bug only a crash during recovery shows --------------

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

/// Opening the store runs its recovery, which rewrites the data file. Every
/// acknowledged value is then in it, in order from the start.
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
fn test_careful_fold_passes_every_state_and_every_second_crash() {
    let report = Outage::new()
        .budget(Budget::exhaustive())
        .recovery(Budget::exhaustive())
        .run(fold_workload(), fold_check(FoldFlavor::Careful))
        .unwrap();
    assert!(report.exhaustive, "{report}");
    assert!(report.recovery_exhaustive, "{report}");
    assert!(report.recovery_states_checked > 0, "{report}");
    assert!(report.recovery_crash_points > 0, "{report}");
}

#[test]
fn test_truncate_before_sync_passes_when_recovery_is_never_cut() {
    // Recovery that runs to its end leaves nothing wrong: with crashes
    // during recovery off, every state of the model passes.
    let report = Outage::new()
        .budget(Budget::exhaustive())
        .without_recovery_crashes()
        .run(fold_workload(), fold_check(FoldFlavor::TruncatesBeforeSync))
        .unwrap();
    assert!(report.exhaustive, "{report}");
    assert_eq!(report.recovery_states_checked, 0);
    assert!(!report.recovery_exhaustive);
}

#[test]
fn test_truncate_before_sync_is_caught_by_a_crash_during_recovery() {
    let run = || outage::check(fold_workload(), fold_check(FoldFlavor::TruncatesBeforeSync));
    let failure = failed(run());
    assert!(
        failure.message().contains("acknowledged and is gone"),
        "{failure}"
    );
    let second = failure
        .recovery_crash()
        .expect("the failure needs a second crash");
    // The second crash took recovery's writes of the data file and kept the
    // emptied journal.
    assert!(
        second.lost().iter().any(|l| l.contains("write data")),
        "{failure}"
    );
    assert!(
        !second.lost().iter().any(|l| l.contains("journal")),
        "{failure}"
    );
    let text = failure.to_string();
    assert!(text.contains("a crash during recovery"), "{text}");
    assert!(text.contains("second crash:"), "{text}");
    assert!(text.contains(".during_recovery("), "{text}");

    // The same run finds the same state.
    let again = failed(run());
    assert_eq!(again.replay(), failure.replay());
    assert_eq!(again.to_string(), text);

    // And the state it names fails alone.
    let replay = failure.replay().unwrap();
    assert!(replay.recovery_crash().is_some());
    let alone = failed(
        Outage::new()
            .replay(replay)
            .run(fold_workload(), fold_check(FoldFlavor::TruncatesBeforeSync)),
    );
    assert_eq!(alone.message(), failure.message());
    assert_eq!(
        alone.recovery_crash().map(|c| c.point()),
        Some(replay.recovery_crash().unwrap().0)
    );
    // The first crash alone, without the second, passes.
    let first_only = Outage::new()
        .replay(outage::Replay::new(replay.point(), replay.state()))
        .run(fold_workload(), fold_check(FoldFlavor::TruncatesBeforeSync))
        .unwrap();
    assert_eq!(first_only.states_checked, 1);
}

// ----- the shelf: two name changes, one directory sync -----------------------------------

fn shelf_workload(
    flavor: ShelfFlavor,
) -> impl FnOnce(&Path, &mut Acks<u64>) -> std::io::Result<()> {
    move |dir, acks| {
        for generation in 0..4u64 {
            toys::shelf_put(dir, generation, 100 + generation, flavor)?;
            acks.push(100 + generation);
        }
        Ok(())
    }
}

/// The value read is the last acknowledged one, or the one being put.
fn shelf_check(dir: &Path, acked: &[u64]) -> Result<(), String> {
    let last = acked.last().copied().unwrap_or(0);
    match toys::shelf_get(dir).map_err(|e| format!("the shelf does not open: {e}"))? {
        Some(value) if value == last || value == last + 1 => Ok(()),
        Some(value) => Err(format!("the shelf holds {value}; {last} was acknowledged")),
        None => Err(format!(
            "value {last} was acknowledged and no generation is left"
        )),
    }
}

#[test]
fn test_careful_shelf_passes_every_state_under_every_name_rule() {
    for model in [Model::strict(), Model::ordered(), Model::unordered()] {
        let report = Outage::new()
            .model(model)
            .budget(Budget::exhaustive())
            .run(shelf_workload(ShelfFlavor::Careful), shelf_check)
            .unwrap();
        assert!(report.exhaustive, "{model:?}: {report}");
    }
}

#[test]
fn test_one_directory_sync_for_two_changes_passes_while_names_keep_their_order() {
    for model in [Model::strict(), Model::ordered()] {
        let report = Outage::new()
            .model(model)
            .budget(Budget::exhaustive())
            .run(shelf_workload(ShelfFlavor::OneDirSync), shelf_check)
            .unwrap();
        assert!(report.exhaustive);
    }
}

#[test]
fn test_one_directory_sync_for_two_changes_is_caught_under_the_unordered_rule() {
    let failure = failed(
        Outage::new()
            .model(Model::unordered())
            .run(shelf_workload(ShelfFlavor::OneDirSync), shelf_check),
    );
    assert!(
        failure
            .message()
            .contains("value 100 was acknowledged and no generation is left"),
        "{failure}"
    );
    // Reduced to the one loss that matters: the new name, with the removal
    // of the old one kept.
    assert_eq!(failure.lost().len(), 1, "{failure}");
    assert!(failure.lost()[0].contains("create gen-1"), "{failure}");
    assert!(failure.to_string().contains("in any order"), "{failure}");
    // The state can be built again from the report.
    let again = failed(
        Outage::new()
            .model(Model::unordered())
            .replay(failure.replay().unwrap())
            .run(shelf_workload(ShelfFlavor::OneDirSync), shelf_check),
    );
    assert_eq!(again.message(), failure.message());
}

// ----- the spool: a file cut and written again --------------------------------------------

/// Each acknowledgement is the list of contents the spool may have from
/// then on: one when nothing is in flight, two around an append or a reset.
fn spool_workload(
    flavor: SpoolFlavor,
) -> impl FnOnce(&Path, &mut Acks<Vec<Vec<u64>>>) -> std::io::Result<()> {
    move |dir, acks| {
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
        Ok(())
    }
}

fn spool_check(dir: &Path, acked: &[Vec<Vec<u64>>]) -> Result<(), String> {
    let found = Spool::recover(dir).map_err(|e| format!("the spool does not open: {e}"))?;
    match acked.last() {
        Some(allowed) if !allowed.contains(&found) => Err(format!(
            "the spool holds {found:?}; it may hold {allowed:?}"
        )),
        _ => Ok(()),
    }
}

#[test]
fn test_careful_spool_passes_every_state_with_stale_bytes() {
    let report = Outage::new()
        .model(Model::strict().stale(true))
        .budget(Budget::exhaustive())
        .run(spool_workload(SpoolFlavor::Careful), spool_check)
        .unwrap();
    assert!(report.exhaustive, "{report}");
}

#[test]
fn test_a_file_cut_and_written_again_passes_while_lost_bytes_read_as_zeroes() {
    let report = Outage::new()
        .budget(Budget::exhaustive())
        .run(spool_workload(SpoolFlavor::CutsAndRewrites), spool_check)
        .unwrap();
    assert!(report.exhaustive, "{report}");
}

#[test]
fn test_a_file_cut_and_written_again_is_caught_with_stale_bytes() {
    let failure = failed(
        Outage::new()
            .model(Model::strict().stale(true))
            .run(spool_workload(SpoolFlavor::CutsAndRewrites), spool_check),
    );
    // The first record of the first round, read as the first of the second.
    assert!(
        failure
            .message()
            .contains("the spool holds [1]; it may hold [[], [11]]"),
        "{failure}"
    );
    assert!(
        failure.to_string().contains("can show stale bytes"),
        "{failure}"
    );
    assert!(
        failure
            .lost()
            .iter()
            .any(|l| l.contains("stale bytes are there instead")),
        "{failure}"
    );
    let again = failed(
        Outage::new()
            .model(Model::strict().stale(true))
            .replay(failure.replay().unwrap())
            .run(spool_workload(SpoolFlavor::CutsAndRewrites), spool_check),
    );
    assert_eq!(again.message(), failure.message());
}
