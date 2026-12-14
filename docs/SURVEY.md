<h1 align="center">
    <img width="99" alt="Rust logo" src="https://raw.githubusercontent.com/jamesgober/rust-collection/72baabd71f00e14aa9184efcb16fa3deddda3a0a/assets/rust-logo.svg">
    <br>
    <b>outage</b>
    <br>
    <sub><sup>SURVEY</sup></sub>
</h1>
<div align="center">
    <sup>
        <a href="../README.md" title="Project Home"><b>HOME</b></a>
        <span>&nbsp;│&nbsp;</span>
        <a href="./README.md" title="Documentation"><b>DOCS</b></a>
        <span>&nbsp;│&nbsp;</span>
        <a href="./CRASH-MODEL.md" title="Crash Model"><b>CRASH MODEL</b></a>
    </sup>
</div>

<br>

The kernel backend runs code as it is: nothing in it is replaced, so it can be pointed at a storage crate straight from crates.io. This page is what happened when it was pointed at nine of them, ten configurations in all.

Nine configurations pass. One fails, and reproduces a report that has been open against that crate since 2023. Both kinds of result are given in the same detail, and both are small: one plain workload per crate and one larger one, one kernel, two file systems. Read [what a pass means](#what-a-pass-means-and-what-it-does-not) before quoting either.

- [Results](#results)
- [sled 0.34.7](#sled-0347)
- [What each workload does](#what-each-workload-does)
- [The larger workload](#the-larger-workload)
- [The rule](#the-rule)
- [The states checked](#the-states-checked)
- [What a pass means, and what it does not](#what-a-pass-means-and-what-it-does-not)
- [Run it again](#run-it-again)
- [If a crate fails](#if-a-crate-fails)

## Results

One run, on GitHub's `ubuntu-26.04` runner, kernel `7.0.0-1020-azure`, Rust 1.100.1, on the code that is outage 0.9.3: [run 49271724341](https://github.com/jamesgober/outage/actions/runs/49271724341), 2026-12-14. The numbers are that run's, and its log prints them. A cell reads: crash states checked, at how many crash points. The counts move a little from run to run with the timing of the file system's own writeback; the outcomes have been the same in every run of these workloads so far. This table was first filled from [run 47751541989](https://github.com/jamesgober/outage/actions/runs/47751541989) of 2026-12-07, and the survey ran again on outage 0.4.0 in [run 48412798558](https://github.com/jamesgober/outage/actions/runs/48412798558) of 2026-12-09; every outcome was the same each time. The counts here are lower than in those runs, at about the same crash points: since 0.9.3 a choice of cached writes that is the device after one of those writes is checked once, not twice. The [section on sled](#sled-0347) was written with the run of 2026-12-07, and where it says "this run" it means that one.

| Crate | Version | A record is durable after | ext4 | XFS |
|---|---|---|---|---|
| [redb](https://crates.io/crates/redb) | 5.0.1 | `WriteTransaction::commit()` with `Durability::Immediate` (the default) | passes: 461 at 208 | passes: 350 at 150 |
| [sled](https://crates.io/crates/sled) | 0.34.7 | `Db::flush()` | **fails** at the first record, [see below](#sled-0347) | **fails** at the first record, [see below](#sled-0347) |
| [fjall](https://crates.io/crates/fjall) | 3.1.13 | `Database::persist(PersistMode::SyncAll)` | passes: 270 at 146 | passes: 133 at 113 |
| [okaywal](https://crates.io/crates/okaywal) | 0.3.1 | `EntryWriter::commit()` | passes: 84 at 69 | passes: 82 at 67 |
| SQLite, rollback journal | 3.54.1, through [rusqlite](https://crates.io/crates/rusqlite) 0.43.0 | `COMMIT` with `journal_mode=DELETE`, `synchronous=EXTRA` | passes: 1,069 at 460 | passes: 235 at 204 |
| SQLite, write-ahead log | 3.54.1, through rusqlite 0.43.0 | `COMMIT` with `journal_mode=WAL`, `synchronous=FULL` | passes: 444 at 192 | passes: 133 at 102 |
| [wal-db](https://crates.io/crates/wal-db) | 1.4.1 | `append_and_sync`, segmented log with 16 KiB segments | passes: 336 at 157 | passes: 117 at 96 |
| [lsm-db](https://crates.io/crates/lsm-db) | 1.10.0 | `Lsm::put` with the `durability` feature | passes: 406 at 187 | passes: 124 at 101 |
| [page-db](https://crates.io/crates/page-db) | 1.1.0 | `PageFile::write_page`, then `PageFile::sync()`; direct I/O, 4,096-byte pages | passes: 401 at 173 | passes: 95 at 80 |
| [emdb](https://crates.io/crates/emdb) | 1.1.0 | `Emdb::flush()` | passes: 322 at 156 | passes: 113 at 90 |

wal-db, lsm-db, page-db and emdb are my own crates. They are in the table on the same terms as the others: same workload, same rule, same runs.

**SQLite's rollback journal needs `synchronous=EXTRA` for this, and SQLite says so.** Its documentation: "FULL is not necessarily durable across a power loss in rollback mode, so if durability is desired, it is best to set the synchronous mode to EXTRA." My first version of this workload used `FULL` and called a commit durable, and the survey showed the last commit rolled back, exactly as documented. The mistake was the workload's. It is here because it is the kind of thing this tool is for: the setting looked right and was not the one the documentation gives.

## sled 0.34.7

This is sled 0.34.7, released in 2021 and still the newest stable release on crates.io. sled's main branch is a rewrite (the 1.0 alphas); it was not run, and nothing here is about it.

**What was observed.** The workload opens a database, inserts one record, calls `Db::flush()`, and acknowledges the record when `flush()` returns. In the device state the kernel backend rebuilt for that moment, the record is absent: sled 0.34.7 opens, and its tree is empty. The same on ext4 and on XFS, at the first acknowledgement, in every run: two earlier runs and this one, six device logs in all. The report below is this run's, on ext4.

```text
outage: a crash state fails the check
  the check said:  1 records were acknowledged and 0 came back
  crash point:     just after operation 151 of 232 (mark a0)
  acknowledged:    1 before the crash
  the crash took:  nothing that was pending
```

"Nothing that was pending" means no cached write had to be dropped to get there: the device, exactly as it stood when `flush()` returned, does not hold the record.

**What it contradicts.** The documentation of `flush` in 0.34.7: "Synchronously flushes all dirty IO buffers and calls fsync. If this succeeds, it is guaranteed that all previous writes will be recovered if the system crashes."

**Why.** On Linux, 0.34.7 writes its log with `pwrite` followed by `sync_file_range`, and calls `fsync` there only when `sync_file_range` is not available ([`src/pagecache/iobuf.rs`](https://github.com/spacejam/sled/blob/v0.34.7/src/pagecache/iobuf.rs), in `write_to_log`). `sync_file_range` starts and waits for writeback of the file's data pages. It does not flush the device's write cache and does not commit the file's metadata. A real `fsync` comes from the background flush thread, every 500 ms by default, so the window is short. It is not zero, and `flush()` returns inside it.

**This is a known, open report, not a discovery.** [spacejam/sled#1452](https://github.com/spacejam/sled/issues/1452), "Data is not written durably", has said the same since July 2023. What this page adds is a reproduction with a tool, the exact state, and a command to rerun it.

**What was not shown.** Loss on a physical drive. The backend models a device whose write cache is lost at a power cut, which is what a drive without power-loss protection has; a drive that keeps its cache would keep the record. Nobody cut power to anything for this. And it is one workload on one kernel: nothing here says anything about what sled 0.34.7 does once its background thread has run, or on another platform. Off Linux, 0.34.7 calls `fsync` on this path.

## What each workload does

The same thing in every crate, in that crate's own words:

1. open a new store in an empty directory;
2. write record 0, make it durable with the call that crate's documentation gives for that, and acknowledge it;
3. only then write record 1, and so on, to record 15;
4. close the store.

A record is 64 to 6,063 bytes that say which record they are; the longer ones span more than one 4,096-byte block. One thread writes. Nothing is read, updated or deleted during the workload.

| Target | A record is | Durable after | Source |
|---|---|---|---|
| redb | a row of one table, a write transaction each | `commit()`, with the default `Durability::Immediate` | [redb.rs](../survey/src/targets/redb.rs) |
| sled 0.34.7 | a key and a value | `Db::flush()` | [sled.rs](../survey/src/targets/sled.rs) |
| fjall | a key and a value in one keyspace | `Database::persist(PersistMode::SyncAll)` | [fjall.rs](../survey/src/targets/fjall.rs) |
| okaywal | an entry with one chunk | `EntryWriter::commit()` | [okaywal.rs](../survey/src/targets/okaywal.rs) |
| SQLite, rollback journal | a row, a transaction each | `COMMIT` with `journal_mode=DELETE`, `synchronous=EXTRA` | [sqlite.rs](../survey/src/targets/sqlite.rs) |
| SQLite, write-ahead log | a row, a transaction each | `COMMIT` with `journal_mode=WAL`, `synchronous=FULL` | [sqlite.rs](../survey/src/targets/sqlite.rs) |
| wal-db | a log record, 16 KiB segments so the log rolls over | `append_and_sync` | [wal_db.rs](../survey/src/targets/wal_db.rs) |
| lsm-db | a key and a value | `put`, with the `durability` feature | [lsm_db.rs](../survey/src/targets/lsm_db.rs) |
| page-db | one 4,096-byte page, direct I/O | `write_page`, then `sync()` | [page_db.rs](../survey/src/targets/page_db.rs) |
| emdb | a key and a value | `flush()` | [emdb.rs](../survey/src/targets/emdb.rs) |

SQLite is the library bundled by rusqlite, built with rusqlite's defaults.

## The larger workload

Sixteen records written once each leave most of a storage crate unused. The second workload, `--load churn`, is 96 steps over 24 keys: a value written, written again, and every sixth step a delete. A value is 64 to 6,063 bytes, and every eighth step writes 40,000 to 48,999. Each step is made durable and acknowledged before the next, as in the plain workload. Half-way, before step 48, the crate's own housekeeping runs where it has a call for it:

| Target | Half-way |
|---|---|
| redb | `Database::compact` |
| fjall | nothing asked for |
| okaywal | nothing; 96 entries, checkpointing left off as in the plain workload |
| SQLite, rollback journal | `VACUUM` |
| SQLite, write-ahead log | `PRAGMA wal_checkpoint(TRUNCATE)` |
| wal-db | nothing; 96 records over 16 KiB segments |
| lsm-db | `Lsm::flush`, the write buffer to a run |
| page-db | nothing; twelve pages rewritten in place, a sync after each |
| emdb | `Emdb::compact` |

The rule is the plain one carried over to updates and deletes: after a crash a key holds the value of its last acknowledged step, or of the step that was running; a key whose delete was acknowledged is gone; nothing reads back that was never written. For the two logs it is the plain rule on 96 records.

sled 0.34.7 is not run under it. It fails the plain workload at the first record, and a longer run would say the same thing again.

The same run as the first table, on GitHub's `ubuntu-26.04` runner, kernel `7.0.0-1020-azure`, Rust 1.100.1, on the code that is outage 0.9.3: [run 49271724341](https://github.com/jamesgober/outage/actions/runs/49271724341), 2026-12-14. An earlier one, [run 48429690521](https://github.com/jamesgober/outage/actions/runs/48429690521), had the same nine outcomes and higher counts, for the reason given under the first table. Whole writes, one power cut, at most 4 subsets of each run of cached writes (the plain run takes 16; the larger workload has several times the log).

| Crate | Version | ext4 | XFS |
|---|---|---|---|
| redb | 5.0.1 | passes: 1,320 at 987 | passes: 1,168 at 858 |
| fjall | 3.1.13 | passes: 983 at 695 | passes: 487 at 456 |
| okaywal | 0.3.1 | passes: 314 at 310 | passes: 310 at 307 |
| SQLite, rollback journal | 3.54.1, through rusqlite 0.43.0 | passes: 3,780 at 2,823 | passes: 1,494 at 1,293 |
| SQLite, write-ahead log | 3.54.1, through rusqlite 0.43.0 | passes: 1,281 at 981 | passes: 613 at 511 |
| wal-db | 1.4.1 | passes: 1,710 at 1,247 | passes: 696 at 646 |
| lsm-db | 1.10.0 | passes: 1,200 at 882 | passes: 528 at 475 |
| page-db | 1.1.0 | passes: 424 at 388 | passes: 321 at 318 |
| emdb | 1.1.0 | passes: 1,117 at 820 | passes: 512 at 458 |

Nine of nine pass on both file systems. [What a pass means](#what-a-pass-means-and-what-it-does-not) holds here as it does above: it is one workload, with one writer, and a pass says the crate kept its word on the states this run reached.

## The rule

After a power cut the store is opened again the ordinary way and everything in it is read back. With `n` records acknowledged before the cut:

- the store opens;
- records 0 to `n - 1` are there, each with the bytes that were written;
- record `n` may be there too: it was being written, or was durable and not yet acknowledged;
- nothing else is: no gap, no record out of order, no record with other bytes, no record that had not been started.

SQLite must also answer `ok` to `PRAGMA integrity_check`.

page-db is the layer under a storage engine and promises less than one, so its rule is its own: every acknowledged page reads back unchanged; the page that was being written may be whole, or absent, or damaged and reported as damaged by `read_page`; no page reads back without an error and with bytes that were never written to it.

The rule is the `judge` function in [common.rs](../survey/src/common.rs).

## The states checked

The workload runs once on a real file system on a `dm-log-writes` device, which records what reaches the block device. Then, from the first acknowledgement on, the device is rebuilt as it stood:

- after every logged entry: every write, every flush, every acknowledgement;
- for each run of writes still in the device's cache before a flush, with only some of them applied, up to 16 choices per run. A choice that keeps the first writes and no others is the device after one of those writes, which the line above has, so it is checked once.

Each of those is mounted, so the file system replays its own journal as it would after a power cut, and the rule is applied to what the crate finds there. [CRASH-MODEL.md](CRASH-MODEL.md) has the backend's rules in full.

## What a pass means, and what it does not

A pass means: on this file system, on this kernel, for this workload, no state checked broke the rule.

It does not mean the crate has no crash bug. A pass is not a proof, and the one failure is not a count of anything.

- **The workload is small and plain.** Sixteen records, one writer, no deletes, no updates, no compaction, no checkpoint, no large values, no second table. Most crash bugs that have been found in real stores needed more than this to show.
- **One way of using each crate.** Each has other durability settings, other write paths and other platforms. None of those was run.
- **Whole writes.** In the run tabulated here a write is applied whole or not at all. Since 0.4 the backend can also cut a write short at a block boundary, and the survey does it with `--tears`. A run with torn writes is not in this table.
- **One power cut.** Since 0.4 the backend can also cut the recovery each state triggers, and the survey does it with `--second-crash`. A run with a second power cut is not in this table either.
- **A loop device, not a drive.** A drive that acknowledges a flush and loses the data anyway is outside what this can see.
- **Two file systems, one kernel.** ext4 and XFS, as GitHub's Ubuntu runner ships them.

## Run it again

On GitHub, from a fork or this repository: the **Survey** workflow ([survey.yml](../.github/workflows/survey.yml)) runs by hand and once a week.

```bash
gh workflow run survey.yml
gh workflow run survey.yml -f tears=3 -f second=true
```

On a Linux machine with root (or passwordless `sudo`) and the `dm-log-writes` module:

```bash
cargo build --release --locked --manifest-path survey/Cargo.toml
sudo mkdir -p /mnt/outage
survey/target/release/outage-survey kernel --fs ext4 \
    --work /tmp/outage-survey --mount /mnt/outage --show-failures
```

That is the run in the table. `--tears 3` also cuts each write at up to three block boundaries, and `--second-crash` also cuts the recovery of each state. `--faults N` is another run: the workload once for one acknowledgement in every N, on a device that fails right after it. `--fs xfs` for XFS, a target's name at the end to run one (`outage-survey list` prints them), and `outage-survey dry` to run every workload once with no power cut, which needs no root and no kernel module. On Windows nine of the ten run that way; okaywal's workload stops with an access error there.

The versions are pinned: [survey/Cargo.toml](../survey/Cargo.toml) names each crate with `=`, and [survey/Cargo.lock](../survey/Cargo.lock) holds everything under them.

## If a crate fails

Then its maintainer hears first.

In the workflow, a failure that this page does not already describe prints one line: how many targets failed. Not which. The whole result is written to a file that the next step encrypts with the public key in [survey/report-key.pem](../survey/report-key.pem), and only that is kept. I open it, run it again, cut it down to the smallest workload that still fails, and read the crate's documentation to see whether it breaks something the crate actually promises. If it does, it goes to the maintainer, and this page says nothing until that is settled.

sled 0.34.7 is on this page because there was nothing left to keep back: the report it reproduces is public, and has been since 2023. I have not opened or commented on anything in sled's repository over it.

Run the survey yourself with `--show-failures` and you see everything; what you do with it is yours to decide, and I would ask for the same order.
