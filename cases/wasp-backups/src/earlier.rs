//! What an earlier build of wasp (gateway-io b11346e) does for `--from upgrade`, in this
//! same source built on that build (`earlier/Cargo.toml`): it makes the
//! site the upgrade starts from, and it starts and stops a site as that
//! build would.
//!
//! ```text
//! wasp-backups-earlier earlier-make DIR   # a sealed site, a finished pass, more items, closed
//! wasp-backups-earlier earlier-open DIR   # the database opened and closed
//! wasp-backups-earlier earlier-back DIR K  # back on the site: a round from item K, a pass, closed
//! ```

use std::path::Path;

use super::{PER_ROUND, Site, new_secret, text};

/// Items the earlier build makes: two rounds, the backup taken between
/// them, so the backup holds the first round and the database both.
pub(super) const MADE: usize = 2 * PER_ROUND;

/// Items the backup from before the upgrade holds.
pub(super) const IN_OLD_BACKUP: usize = PER_ROUND;

/// `earlier-make DIR`: the master secret, the site, a round, a finished
/// pass, a round, and the clean close. Prints what it made.
pub(super) fn make(args: &[String]) -> Result<(), String> {
    let dir = Path::new(args.first().ok_or("earlier-make DIR")?);
    std::fs::create_dir_all(dir).map_err(text)?;
    new_secret(&dir.join("gate.key"))?;
    let site = Site::open(dir, true)?;
    site.fill()?;
    let mut made = 0;
    for _ in 0..PER_ROUND {
        site.make(dir, made)?;
        made += 1;
    }
    let pass = site.pass(dir);
    if !pass.finished {
        return Err(format!(
            "the earlier build's pass did not finish: {:?}; files: {:?}",
            pass.made, pass.blobs
        ));
    }
    for _ in 0..PER_ROUND {
        site.make(dir, made)?;
        made += 1;
    }
    site.close()?;
    if made != MADE {
        return Err(format!("the earlier build made {made} items, not {MADE}"));
    }
    println!("made {made}");
    Ok(())
}

/// `earlier-open DIR`: the earlier build's start and stop, as far as the
/// database goes: it opens (recovering the folder after a crash) and
/// closes cleanly.
pub(super) fn open(args: &[String]) -> Result<(), String> {
    let dir = Path::new(args.first().ok_or("earlier-open DIR")?);
    Site::open(dir, true)?.close()
}

/// `earlier-back DIR K`: the earlier build back on a site this build
/// upgraded, as after a rollback: it opens it, makes a round of items from
/// item `K` on, runs a pass into the same backup folder, and closes.
/// Prints what it made and whether the pass finished.
pub(super) fn back(args: &[String]) -> Result<(), String> {
    let dir = Path::new(args.first().ok_or("earlier-back DIR K")?);
    let from: usize = args
        .get(1)
        .and_then(|k| k.parse().ok())
        .ok_or("earlier-back DIR K")?;
    let site = Site::open(dir, true)?;
    for k in from..from + PER_ROUND {
        site.make(dir, k)?;
    }
    let pass = site.pass(dir);
    site.close()?;
    println!(
        "made {PER_ROUND}, pass {}: {:?}",
        if pass.finished {
            "finished"
        } else {
            "not finished"
        },
        pass.made
    );
    Ok(())
}
