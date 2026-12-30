//! `--from upgrade`: the first backup pass after an upgrade from an earlier
//! build of wasp (gateway-io b11346e, nex-db 0.9.55, the case's fixed
//! starting point) to this one (nex-db 0.9.57), and the upgrade step before
//! it.
//!
//! The workload, all on the logged device and sealed, as a site with a
//! master secret runs:
//! 1. The earlier build (`--earlier EXE`, this source built by
//!    `earlier/Cargo.toml`) makes the site: a round of items, a finished
//!    pass, another round, the clean close.
//! 2. `wasp db upgrade --reauthenticate` ([`wasp::upgrade_database`]),
//!    which must accept the database.
//! 3. The site opens on this build, and its first pass must check, mark
//!    and put the old backup aside as `nex.<time>.before-upgrade` and
//!    finish a new base. A round, a second pass, the close.
//!
//! The check, on each state a power cut leaves:
//! - Up to the end of the upgrade step: the same command again, or when it
//!   refuses, the earlier build's start and stop and then the command,
//!   must end with an accepted database.
//! - The site opens on this build with every item made, whole.
//! - The backup from before the upgrade is found: in place, as the earlier
//!   build left it, and restoring whole (with its mark when it has one,
//!   else on the operator's word with `--trust-unmarked-copy`), while a
//!   restore of the backup folder refuses it and says why; or put aside,
//!   restoring whole with its mark and the master secret. Once pass 1
//!   returned, it is put aside and the backup folder restores whole.
//! - Put aside before the first pass after the upgrade returned: a
//!   restore of the backup folder restores whole, or refuses and names
//!   that copy and how to restore it.
//! - The next pass finishes, and leaves no NEEDS-A-PERSON, no copy put
//!   aside as unreadable, and one copy from before the upgrade: that copy
//!   restores with its mark, and the backup folder restores whole with
//!   every item the site holds.
//!
//! `--from upgrade-stop` runs the site after the upgrade step as wasp runs
//! it: the first pass after the upgrade runs beside the start, and the stop
//! comes while it is still running (see `stop.rs`). The check is the same.
//!
//! `--from upgrade-back` closes the site after pass 1 and a round, and
//! puts the earlier build back on it, as a rollback does: it opens the
//! site, makes a round, runs a pass into the same backup folder and
//! closes. Then the upgrade step again, and pass 3 on this build, which
//! must put the backup the earlier build added to aside as a second copy
//! from before an upgrade, marked, and begin a new base. On each state
//! from the earlier build's run on, the check goes forward again (the
//! upgrade step as above, the earlier build's start and stop first when
//! it refuses), and every copy from before an upgrade must restore with
//! its mark.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    process::Command,
};

use super::{
    Ack, EARLIER, IN_OLD_BACKUP, MADE, PER_ROUND, ROUNDS, Site, UPGRADE_BACK, UPGRADE_STOP, from,
    outcome, pass, push, restore_whole, round, scratch_dir, set_place, text, write_synced,
};

/// `--plant upgrade-marked`, with `--stop-after 6` (pass 1 begun): the
/// backup from before the upgrade marked where it is, as a pass that
/// stopped after the mark and before it put the copy aside leaves it. The
/// check must accept it, and the next pass put the copy aside.
pub(super) fn plant_marked(dir: &Path, acked: &[Ack]) -> Result<(), String> {
    let begun = acked.iter().any(|a| matches!(a, Ack::PassTry { n: 1, .. }));
    let returned = acked.iter().any(|a| matches!(a, Ack::Pass { n: 1, .. }));
    if !begun || returned {
        return Err(
            "--plant upgrade-marked needs --from upgrade --stop-after 6 (pass 1 begun, not returned)"
                .to_owned(),
        );
    }
    let master = wasp::secret::read(&dir.join("gate.key"))?;
    let db_key = wasp::secret::derive(&master, wasp::secret::DATABASE_KEY)?;
    let key = wasp::upgrade_mark::key_of(&db_key)?;
    let at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_err(text)?
        .as_secs();
    wasp::upgrade_mark::write(&dir.join("backup").join("nex"), &key, at)
}

/// The config `wasp db upgrade` reads: the database beside the master
/// secret in `dir`.
fn config(dir: &Path) -> Result<wasp_core::suite::config::Config, String> {
    let db = dir.join("nex").to_string_lossy().replace('\\', "/");
    wasp_core::suite::config::Config::from_text(&format!(
        "[content]\nstore = \"nex\"\n\n[nex]\npath = \"{db}\"\nlock_wait = \"0s\"\n"
    ))
    .map_err(text)
}

/// `wasp db upgrade --reauthenticate` with the site stopped.
fn upgrade(dir: &Path) -> Result<String, String> {
    wasp::upgrade_database(&config(dir)?, dir, false, true)
}

fn earlier_exe() -> Result<PathBuf, String> {
    EARLIER
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .clone()
        .ok_or_else(|| "--from upgrade needs --earlier EXE, the earlier build".to_owned())
}

/// The earlier build, `what` (`earlier-make` or `earlier-open`) on `dir`.
fn earlier(what: &str, dir: &Path) -> Result<String, String> {
    earlier_with(what, dir, &[])
}

/// The earlier build, `what` on `dir` with `more` after it.
fn earlier_with(what: &str, dir: &Path, more: &[String]) -> Result<String, String> {
    let out = Command::new(earlier_exe()?)
        .arg(what)
        .arg(dir)
        .args(more)
        .output()
        .map_err(|e| format!("the earlier build: {e}"))?;
    let said = String::from_utf8_lossy(&out.stdout).into_owned();
    if !out.status.success() {
        return Err(format!(
            "the earlier build's {what} failed: {}{}",
            said,
            String::from_utf8_lossy(&out.stderr)
        ));
    }
    Ok(said)
}

/// Everything written so far on its way to the disk.
fn sync_all() {
    let _ = Command::new("sync").status();
}

/// The copies put aside at an upgrade in the backup folder `to`.
fn before_upgrade_copies(to: &Path) -> Vec<PathBuf> {
    let mut found: Vec<PathBuf> = std::fs::read_dir(to)
        .into_iter()
        .flatten()
        .filter_map(Result::ok)
        .filter(|e| {
            e.file_name()
                .to_str()
                .and_then(|n| n.strip_prefix("nex."))
                .and_then(|n| n.strip_suffix(".before-upgrade"))
                .is_some_and(|t| !t.is_empty() && t.bytes().all(|b| b.is_ascii_digit()))
        })
        .map(|e| e.path())
        .collect();
    found.sort();
    found
}

/// What each file of the backup from before the upgrade holds, the marks
/// left out: a pass writes those into the backup it puts aside.
fn old_prints(nex: &Path) -> BTreeMap<String, u64> {
    super::file_prints(nex)
        .into_iter()
        .filter(|(f, _)| {
            ![
                wasp::backup::GOOD,
                wasp::backup::ENDED,
                wasp::backup::UNSURE,
                wasp::upgrade_mark::MARK,
            ]
            .contains(&f.as_str())
        })
        .collect()
}

pub(super) fn workload(
    dir: &Path,
    acks: &mut outage::Acks<Ack>,
    sealed: bool,
) -> Result<(), String> {
    if !sealed {
        return Err(
            "--from upgrade runs sealed only: a site on this build always has a master secret"
                .to_owned(),
        );
    }
    push(acks, Ack::EarlierTry)?;
    let said = earlier("earlier-make", dir)?;
    if said.trim() != format!("made {MADE}") {
        return Err(format!("the earlier build said: {said}"));
    }
    sync_all();
    push(
        acks,
        Ack::Earlier {
            prints: old_prints(&dir.join("backup").join("nex")),
        },
    )?;
    super::stop::step_begins(dir)?;
    push(acks, Ack::UpgradeTry)?;
    let said = upgrade(dir)?;
    if !said.contains("reauthenticated the database") {
        return Err(format!(
            "the upgrade step did not accept the database: {said}"
        ));
    }
    push(acks, Ack::Upgraded)?;
    super::stop::step_ends(dir)?;
    super::stop::after_upgrade()?;
    let site = Site::open(dir, true)?;
    push(acks, Ack::Ready)?;
    if from() == UPGRADE_STOP {
        return super::stop::run_after_upgrade(site, dir, acks, MADE);
    }
    let mut made = MADE;
    // A workload stopped part way (`--stop-after`) closes the site first,
    // so the check finds the database free.
    let run = (|| {
        pass(&site, dir, acks, 1, made, true)?;
        let copies = before_upgrade_copies(&dir.join("backup"));
        if copies.len() != 1 {
            return Err(format!(
                "pass 1 left {} copies from before the upgrade: {copies:?}",
                copies.len()
            ));
        }
        round(&site, dir, acks, &mut made)?;
        if from() != UPGRADE_BACK {
            pass(&site, dir, acks, 2, made, true)?;
        }
        Ok(())
    })();
    if let Err(e) = run {
        let _ = site.close();
        return Err(e);
    }
    site.close()?;
    if from() == UPGRADE_BACK {
        return back(dir, acks, made);
    }
    push(acks, Ack::Closed)
}

/// `--from upgrade-back`, with the site closed after pass 1 and a round:
/// the earlier build back on it, then the upgrade step again and pass 3.
fn back(dir: &Path, acks: &mut outage::Acks<Ack>, mut made: usize) -> Result<(), String> {
    push(acks, Ack::BackTry { from: made })?;
    let said = earlier_with("earlier-back", dir, &[made.to_string()])?;
    if !said.starts_with(&format!("made {PER_ROUND}, pass ")) {
        return Err(format!("the earlier build, back on the site, said: {said}"));
    }
    made += PER_ROUND;
    sync_all();
    push(acks, Ack::Back)?;
    push(acks, Ack::UpgradeAgainTry)?;
    let said = upgrade(dir)?;
    if !said.contains("reauthenticated the database") {
        return Err(format!(
            "after going back, the upgrade step did not accept the database: {said}"
        ));
    }
    push(acks, Ack::UpgradedAgain)?;
    let site = Site::open(dir, true)?;
    let run = (|| {
        push(acks, Ack::Ready)?;
        pass(&site, dir, acks, 3, made, true)?;
        let copies = before_upgrade_copies(&dir.join("backup"));
        if copies.len() != 2 {
            return Err(format!(
                "after going back and the upgrade again, pass 3 left {} copies from before an \
                 upgrade, not 2: {copies:?}",
                copies.len()
            ));
        }
        Ok(())
    })();
    if let Err(e) = run {
        let _ = site.close();
        return Err(e);
    }
    site.close()?;
    push(acks, Ack::Closed)
}

/// One crash state of `--from upgrade`.
pub(super) fn check(dir: &Path, acked: &[Ack]) -> Result<(), String> {
    let Some(prints) = acked.iter().find_map(|a| match a {
        Ack::Earlier { prints } => Some(prints.clone()),
        _ => None,
    }) else {
        set_place(
            "upgrade: while the earlier build made the site".to_owned(),
            true,
        );
        outcome("upgrade: cut while the earlier build made the site (nothing promised)");
        return Ok(());
    };
    // As the cut left them, before the check changes anything.
    let record = dir.join("nex").join(wasp::upgrade_mark::ACCEPTED).exists();
    let old = old_backup_state(&dir.join("backup"));
    let step = acked.contains(&Ack::UpgradeTry);
    let upgraded = acked.contains(&Ack::Upgraded);
    let went_back = acked.iter().any(|a| matches!(a, Ack::BackTry { .. }));
    let again = acked.contains(&Ack::UpgradeAgainTry);
    let forward = !went_back || acked.contains(&Ack::UpgradedAgain);
    set_place(place(acked, record, None, old), upgraded && forward);
    write_synced(&dir.join("outage-check-ran"), "1\n")?;
    if !upgraded || !forward {
        let said = accept(dir, if upgraded { again } else { step })?;
        set_place(place(acked, record, Some(said), old), true);
    }
    let site = Site::open(dir, true).map_err(|e| format!("after the upgrade step: {e}"))?;
    let result = (|| {
        let items = site.items()?;
        holds(acked, &items)?;
        backups(dir, acked, &prints)?;
        start_leg(&site, dir, acked, &items)
    })();
    let closed = site.close();
    result?;
    closed
}

/// Where the old backup is, as the cut left it.
fn old_backup_state(to: &Path) -> &'static str {
    match before_upgrade_copies(to).len() {
        0 if to.join("nex").join(wasp::upgrade_mark::MARK).exists() => {
            "old backup marked, not yet put aside"
        }
        0 => "old backup in place, not marked",
        1 => "old backup put aside",
        _ => "more than one copy put aside",
    }
}

/// Where the cut fell: the step from the acknowledgements, inside the
/// upgrade step from its record and what the command said after it, and
/// where the old backup is.
fn place(acked: &[Ack], record: bool, said: Option<&str>, old: &str) -> String {
    let pass_try = |n| {
        acked
            .iter()
            .any(|a| matches!(a, Ack::PassTry { n: m, .. } if *m == n))
    };
    let pass = |n| {
        acked
            .iter()
            .any(|a| matches!(a, Ack::Pass { n: m, .. } if *m == n))
    };
    let back = acked.iter().any(|a| matches!(a, Ack::BackTry { .. }));
    let step = if back {
        if !acked.contains(&Ack::Back) {
            "while the earlier build ran again"
        } else if !acked.contains(&Ack::UpgradeAgainTry) {
            "after the earlier build ran again, before the upgrade step again"
        } else if !acked.contains(&Ack::UpgradedAgain) {
            match said {
                None => "in the upgrade step again",
                Some(_) => "in the upgrade step again, the command run again",
            }
        } else if !pass_try(3) {
            "after the upgrade step again, before pass 3"
        } else if !pass(3) {
            "in pass 3"
        } else {
            "after pass 3"
        }
    } else if !acked.contains(&Ack::UpgradeTry) {
        "after the earlier build closed the site, before the upgrade step"
    } else if !acked.contains(&Ack::Upgraded) {
        match (record, said) {
            (false, None) => "in the upgrade step, no record yet",
            (true, None) => "in the upgrade step, record written",
            (false, Some("accepted")) => "in the upgrade step, before the record",
            (true, Some("accepted")) => {
                "in the upgrade step, between the record and the acceptance"
            }
            (true, Some(_)) => "in the upgrade step, after the acceptance",
            (false, Some(_)) => "in the upgrade step, after the acceptance, no record",
        }
    } else if !pass_try(1) {
        "after the upgrade step, before pass 1"
    } else if !pass(1) {
        "in pass 1"
    } else if acked.contains(&Ack::Pass {
        n: 1,
        finished: false,
    }) {
        "after the stop cut pass 1 short"
    } else if !pass_try(2) {
        "after pass 1, before pass 2"
    } else if !pass(2) {
        "in pass 2"
    } else {
        "after pass 2"
    };
    format!("upgrade: {step}; {old}")
}

/// Up to the end of the upgrade step: the command again, and when it
/// refuses, the earlier build's start and stop and then the command. What
/// the command said at the end, in a few words.
fn accept(dir: &Path, step_began: bool) -> Result<&'static str, String> {
    let at = if step_began {
        "in the step"
    } else {
        "before the step"
    };
    match upgrade(dir) {
        Ok(said) => {
            outcome(format!(
                "upgrade: cut {at}, the command again: {}",
                kind(&said)
            ));
            Ok(kind(&said))
        }
        Err(first) => {
            earlier("earlier-open", dir).map_err(|e| {
                format!("the command refused ({first}), and then the earlier build: {e}")
            })?;
            let said = upgrade(dir).map_err(|e| {
                format!(
                    "the command refused ({first}); after the earlier build's start and stop it \
                     refused again: {e}"
                )
            })?;
            outcome(format!(
                "upgrade: cut {at}, the command refused ({}), then the earlier build's start \
                 and stop and the command: {}",
                refusal(&first),
                kind(&said)
            ));
            Ok(kind(&said))
        }
    }
}

/// What the upgrade step said it did, in a few words.
fn kind(said: &str) -> &'static str {
    if said.contains("reauthenticated the database") {
        "accepted"
    } else if said.contains("accepted before") {
        "opened as it is, accepted before"
    } else if said.contains("nothing to reauthenticate") {
        "nothing to reauthenticate"
    } else {
        "something else"
    }
}

/// Why the upgrade step refused, in a few words.
fn refusal(why: &str) -> &'static str {
    if why.contains("not closed cleanly") {
        "not closed cleanly"
    } else if why.contains("has restarted") {
        "the machine restarted"
    } else {
        "another refusal"
    }
}

/// Every item made is there whole, the one under way there or not, and
/// nothing else.
fn holds(acked: &[Ack], items: &std::collections::BTreeSet<usize>) -> Result<(), String> {
    let mut may: std::collections::BTreeSet<usize> = (0..MADE).collect();
    for a in acked {
        match a {
            Ack::Item(k) => {
                if !items.contains(k) {
                    return Err(format!("item {k} was made, and the site does not hold it"));
                }
            }
            Ack::ItemTry(k) => {
                may.insert(*k);
            }
            Ack::BackTry { from } => {
                may.extend(*from..*from + PER_ROUND);
            }
            _ => {}
        }
    }
    if acked.contains(&Ack::Back)
        && let Some(from) = acked.iter().find_map(|a| match a {
            Ack::BackTry { from } => Some(*from),
            _ => None,
        })
        && let Some(k) = (from..from + PER_ROUND).find(|k| !items.contains(k))
    {
        return Err(format!(
            "item {k}, made by the earlier build back on the site before its clean close, is gone"
        ));
    }
    if let Some(k) = (0..MADE).find(|k| !items.contains(k)) {
        return Err(format!(
            "item {k}, made by the earlier build before its clean close, is gone"
        ));
    }
    if let Some(k) = items.iter().find(|k| !may.contains(k)) {
        return Err(format!("the site holds item {k}, which was never made"));
    }
    Ok(())
}

/// A whole restore of `backup` (with the master secret in `dir`), and the
/// items it holds.
fn restored_items(
    backup: &Path,
    dir: &Path,
    trust_unmarked: bool,
) -> Result<std::collections::BTreeSet<usize>, String> {
    let scratch = scratch_dir();
    let secret = dir.join("gate.key");
    let result = (|| {
        if trust_unmarked {
            let r = wasp::backup::restore_with(backup, &scratch, Some(&secret), false, None, true)?;
            if !r.whole() {
                return Err(format!("the restore is not whole: {r}"));
            }
        } else {
            restore_whole(backup, &scratch, Some(&secret))?;
        }
        let site = Site::open(&scratch, true)?;
        let items = site.items();
        site.close()?;
        items
    })();
    let _ = std::fs::remove_dir_all(&scratch);
    result.map_err(|e| format!("{}: {e}", backup.display()))
}

fn holds_old(found: &std::collections::BTreeSet<usize>, what: &str) -> Result<(), String> {
    match (0..IN_OLD_BACKUP).find(|k| !found.contains(k)) {
        Some(k) => Err(format!("{what} lacks item {k}, which that backup held")),
        None => Ok(()),
    }
}

/// The backup folder as the cut left it.
fn backups(dir: &Path, acked: &[Ack], prints: &BTreeMap<String, u64>) -> Result<(), String> {
    let to = dir.join("backup");
    let nex = to.join("nex");
    let copies = before_upgrade_copies(&to);
    let pass_1 = acked.contains(&Ack::Pass {
        n: 1,
        finished: true,
    });
    let went_back = acked.iter().any(|a| matches!(a, Ack::BackTry { .. }));
    let pass_3 = acked.contains(&Ack::Pass {
        n: 3,
        finished: true,
    });
    if copies.is_empty() {
        if pass_1 {
            return Err(
                "pass 1 returned, and the backup from before the upgrade is not put aside"
                    .to_owned(),
            );
        }
        // In place: as the earlier build left it.
        let now = old_prints(&nex);
        for (file, print) in prints {
            match now.get(file) {
                None => return Err(format!("the backup from before the upgrade lost {file}")),
                Some(p) if p != print => {
                    return Err(format!(
                        "the backup from before the upgrade has {file} changed"
                    ));
                }
                Some(_) => {}
            }
        }
        // Marked, a pass stopped after the mark and before it put the
        // copy aside: the refusal names that copy and its own folder.
        // Unmarked, it says the backup was started before an upgrade.
        let marked = nex.join(wasp::upgrade_mark::MARK).exists();
        let scratch = scratch_dir();
        let took = wasp::backup::restore(&to, &scratch, Some(&dir.join("gate.key")));
        let _ = std::fs::remove_dir_all(&scratch);
        match took {
            Ok(r) => {
                return Err(format!(
                    "a restore of the backup folder took the backup from before the upgrade: {r}"
                ));
            }
            Err(e)
                if marked
                    && e.contains("is the copy from before it")
                    && e.contains("give its own folder") => {}
            Err(e) if !marked && e.contains("before an upgrade") => {}
            Err(e) => {
                return Err(format!(
                    "a restore of the backup folder refused the backup from before the \
                         upgrade ({}) without saying why: {e}",
                    if marked { "marked" } else { "unmarked" }
                ));
            }
        }
        // Marked, the copy is given by its own folder; unmarked, the
        // folder restores it only on the operator's word.
        let found = if marked {
            restored_items(&nex, dir, false)?
        } else {
            restored_items(&to, dir, true)?
        };
        holds_old(&found, "the backup from before the upgrade")?;
        outcome(if marked {
            "upgrade: the old backup in place, marked, restores with its mark"
        } else {
            "upgrade: the old backup in place, unmarked, restores on the operator's word"
        });
        return Ok(());
    }
    let most = if went_back { 2 } else { 1 };
    if copies.len() > most {
        return Err(format!(
            "{} copies from before an upgrade, {most} at most: {copies:?}",
            copies.len()
        ));
    }
    for copy in &copies {
        let found = restored_items(copy, dir, false)?;
        holds_old(&found, "a copy put aside at an upgrade")?;
    }
    outcome(format!(
        "upgrade: {} put aside, {}",
        copies.len(),
        if copies.len() == 1 {
            "restores with its mark"
        } else {
            "each restores with its mark"
        }
    ));
    // The backup folder as a restore finds it. Up to the items the newest
    // pass that returned finished saw.
    let pass_items = |n: u32| {
        acked
            .iter()
            .find_map(|a| match a {
                Ack::PassTry { n: m, items, .. } if *m == n => Some(*items),
                _ => None,
            })
            .unwrap_or(MADE)
    };
    let (returned, before) = if pass_3 {
        (true, pass_items(3))
    } else if pass_1 && !went_back {
        (true, pass_items(1))
    } else if pass_1 {
        (false, pass_items(1))
    } else {
        (false, 0)
    };
    let marked = nex.join(wasp::upgrade_mark::MARK).exists();
    let scratch = scratch_dir();
    let took = wasp::backup::restore(&to, &scratch, Some(&dir.join("gate.key")));
    let _ = std::fs::remove_dir_all(&scratch);
    let newest = copies
        .last()
        .and_then(|c| c.file_name())
        .map_or_else(String::new, |n| n.to_string_lossy().into_owned());
    match took {
        Ok(_) => {
            let found = restored_items(&to, dir, false)?;
            if let Some(k) = (0..before).find(|k| !found.contains(k)) {
                return Err(format!(
                    "the backup folder restores without item {k}, which the last pass that \
                     finished saw"
                ));
            }
        }
        // Marked in place: a pass after going back stopped after the mark
        // and before it put the copy aside.
        Err(e)
            if marked
                && e.contains("is the copy from before it")
                && e.contains("give its own folder") =>
        {
            holds_old(
                &restored_items(&nex, dir, false)?,
                "the backup marked in place",
            )?;
            outcome(
                "upgrade: a backup marked in place, refused for the folder, restores with its mark",
            );
        }
        // Put aside, the new base not finished: the refusal names the copy.
        Err(e)
            if !returned
                && e.contains("The backup from before the last upgrade is")
                && e.contains(&newest) =>
        {
            outcome(
                "upgrade: no finished backup since the copy was put aside, the refusal names it",
            );
        }
        // The earlier build added to the backup after going back: one from
        // before an upgrade, unmarked, restored on the operator's word.
        Err(e) if went_back && !pass_3 && !marked && e.contains("before an upgrade") => {
            let found = restored_items(&to, dir, true)?;
            if let Some(k) = (0..before).find(|k| !found.contains(k)) {
                return Err(format!(
                    "the backup the earlier build added to restores without item {k}"
                ));
            }
            outcome(
                "upgrade: the backup the earlier build added to restores on the operator's word",
            );
        }
        Err(e) => {
            return Err(format!(
                "a restore of the backup folder refused, without saying how to restore the copy \
                 from before the upgrade ({}): {e}",
                if returned {
                    "a pass since finished"
                } else {
                    "no pass since finished"
                }
            ));
        }
    }
    Ok(())
}

/// The site's next pass, and what it leaves.
fn start_leg(
    site: &Site,
    dir: &Path,
    acked: &[Ack],
    items: &std::collections::BTreeSet<usize>,
) -> Result<(), String> {
    let to = dir.join("backup");
    let pass = site.pass(dir);
    if !pass.finished {
        return Err(format!(
            "the next pass did not finish: {:?}; files: {:?}",
            pass.made, pass.blobs
        ));
    }
    if to.join(wasp::backup::NEEDS_A_PERSON).exists() {
        return Err("the next pass left NEEDS-A-PERSON".to_owned());
    }
    if let Some(name) = std::fs::read_dir(&to)
        .map_err(text)?
        .filter_map(Result::ok)
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .find(|n| n.ends_with(".unreadable"))
    {
        return Err(format!(
            "the next pass put a copy aside as unreadable: {name}"
        ));
    }
    let copies = before_upgrade_copies(&to);
    // After going back, a second when the earlier build added to the
    // backup before the cut.
    let went_back = acked.iter().any(|a| matches!(a, Ack::BackTry { .. }));
    let want = if went_back { 1..=2 } else { 1..=1 };
    if !want.contains(&copies.len()) {
        return Err(format!(
            "after the next pass, {} copies from before an upgrade: {copies:?}",
            copies.len()
        ));
    }
    for copy in &copies {
        holds_old(
            &restored_items(copy, dir, false)?,
            "after the next pass, a copy put aside at an upgrade",
        )?;
    }
    let found = restored_items(&to, dir, false)?;
    if let Some(k) = items.iter().find(|k| !found.contains(k)) {
        return Err(format!(
            "after the next pass, the backup folder restores without item {k}"
        ));
    }
    Ok(())
}

// The items `items()` looks originals up among cover what this workload makes.
const _: () = assert!(MADE + 2 * PER_ROUND <= ROUNDS * PER_ROUND);
