# wal-db: three findings, rerun against the releases they are about

Three findings outage made in [wal-db](https://crates.io/crates/wal-db), my own write-ahead log, each rerun here against the release that had it and the release that fixed it. All five releases come from crates.io, pinned by version.

| Finding | Has it | Fixed in |
|---|---|---|
| [A truncation that no flush made durable](#a-truncation-that-no-flush-made-durable) | 1.4.0 | 1.4.1 |
| [Records acknowledged after a failed sync](#records-acknowledged-after-a-failed-sync) | 1.5.0 | 1.6.0 |
| [A log directory whose name no sync flushed](#a-log-directory-whose-name-no-sync-flushed) | 1.6.0 | 1.6.1 |

```bash
cargo run --manifest-path cases/wal-db/Cargo.toml
```

It needs `cargo`, `git` (for `git apply`) and the network the first time. It takes a few minutes, most of it compiling. The third finding is on wal-db's Unix code path, which only compiles on a Unix host: on Windows the command reruns the first two and says it left the third out.

## A truncation that no flush made durable

### What it shows

wal-db can keep a log as a directory of segment files. `truncate_after(lsn)` cuts the log after a record, and its docs say the cut is durable when the call returns.

In 1.4.0, when the cut lands exactly where a segment ends, the later segment files are removed and no segment is shrunk. A shrunk segment would have been flushed; a removal is made durable by flushing the directory. On Windows wal-db has no way to flush a directory (the standard library cannot open one there, and wal-db says so in its docs), so on that code path **`truncate_after` returns without having issued a flush of anything**. The removal rests on the file system alone.

outage's ordered rule for names says a removal is durable at the next sync of any file, and not before. Under it, a power cut just after the call returns can leave the removed segment in place, with its records intact and valid. The next open reads them as part of the log:

```text
outage: a crash state fails the check
  the check said:  truncate_after returned, and the reopened log holds 6 records, not 4
  crash point:     just after operation 27 of 28 (ack #7)
  acknowledged:    8 before the crash
  rules:           512-byte blocks; names are durable in order at any sync
  the crash took:
    - operation 26: unlink log/00000000000000000001.wal (the name change did not reach the disk)
  recorded operations up to the crash:
     ...
      22  write log/00000000000000000001.wal @836 +133 durable
      23  sync log/00000000000000000001.wal
      24  ack #5
      25  ack #6        <- truncate_after is about to run
      26  unlink log/00000000000000000001.wal          pending, LOST
      27  ack #7        <- truncate_after returned Ok
```

Between operation 26 and operation 27 there is nothing. That is the finding.

1.4.1 empties the segment that starts at the cut and flushes it before removing it, so the cut no longer depends on a removal. The same test passes every state of the model on it, including every second crash during the recovery that reopening does.

### What it does not show

**That a real NTFS volume loses the removal.** The model says a file system may keep a name change back until something is flushed. Whether NTFS does that with a removal nobody flushed, and for how long, was never tested: nobody cut power to a disk for this. What is established is that 1.4.0 made a durability promise on this path and issued no call that could keep it. wal-db's own 1.4.1 notes say the same.

It is also narrow: segmented logs only, the Windows code path only, a cut that lands exactly on a segment boundary only, and only until the next successful `sync`.

## Records acknowledged after a failed sync

### What it shows

When a `sync` fails, wal-db stops the handle. Up to 1.5.0 its docs said to open the log again, "so recovery decides what survived".

The open could not decide that. After a failed flush, what the flush was to write can still be read back from the cache, and it is not on the disk. The open read those records as good ones. Its own flush had nothing left to write and returned `Ok`. From there `append_and_sync` acknowledged new records written behind records that were only in memory.

outage can make one call fail, and its model has a rule for what a failed sync leaves behind: the blocks it was to write are dropped. They stay readable, and no later sync writes them unless they are written again. The test makes the log, syncs its first record, and then fails one sync of the run: the next one in one run, the one after it in the next, until every sync has failed once. When a call fails, the caller does what the docs say: it stops, drops the handle and opens the log again. A power cut is tried at every point after that.

On 1.5.0, with two records durable, the third record's sync failing, a reopen and a fourth record acknowledged, two records come back:

```text
outage: a crash state fails the check
  the check said:  4 records were acknowledged and 2 came back
  crash point:     just after operation 17 of 27 (ack #2)
  acknowledged:    3 before the crash
  rules:           512-byte blocks; names are durable in order at any sync
  the crash took:
    - operation 13: sync log/00000000000000000000.wal, which FAILED (the sync failed, and not all of what it was to write reached the disk)
  recorded operations up to the crash:
     ...
       9  write log/00000000000000000000.wal @48 +245  durable
      10  sync log/00000000000000000000.wal
      11  ack #1        <- two records are durable
      12  write log/00000000000000000000.wal @293 +442 dropped by the failed sync
      13  sync log/00000000000000000000.wal, which FAILED what it dropped is LOST
      14  sync log/00000000000000000000.wal            <- the flush of the reopened log: Ok
      15  write log/00000000000000000000.wal @735 +639 durable
      16  sync log/00000000000000000000.wal
      17  ack #2        <- append_and_sync returned Ok for the fourth record
```

The third record was never on the disk, and the fourth sits behind the hole it left. The fourth is the one the caller was told is durable.

The fix, in wal-db's 1.6.0 notes: "After a failed sync, opening the log again could acknowledge records that were not on the disk." An open in 1.6.0 writes again every record it cannot vouch for and flushes, before it treats anything as durable. Either the records reach the disk or the open fails. The same test passes every state of the model on 1.6.0, including every second crash during recovery, for every sync that can fail and both ways of carrying on (appending at once, or calling `sync` on the reopened log first and believing every record it holds).

Unlike the first finding, this one is on both code paths. On a Unix host the runner also runs the Unix path under the strict rule, with the same outcome: 1.5.0 fails with the same message, 1.6.0 passes.

### What it does not show

**That a failing disk under a real file system loses the records.** This was shown on outage's in-process backend and nowhere else. No device failed: a failpoint made the `sync` call return an error, and the model's rule supplied what a failure leaves behind. wal-db was not run on a device that fails under ext4, XFS, NTFS or any other file system. wal-db's 1.6.0 notes state the same limit: the fix was reproduced with a store that behaves like the cache, not on a failing device.

The rule itself is what Linux is known to do after a failed flush, and outage's kernel backend has seen a sync tried again return `Ok` with the block still old, on ext4 and on XFS, on one kernel. That is a test of the rule, not of wal-db. What Windows does with the pages of a failed flush was not looked at: the Windows row below is wal-db's Windows code path under the same rule.

It is also narrow. A sync has to fail, and the log has to be opened again before the machine restarts; a restart in between clears the cache and the open reads the disk. The test fails a sync only once the log exists and holds one durable record, and it fails one sync per run.

## A log directory whose name no sync flushed

### What it shows

A segmented log lives in a directory, and `open_segmented` makes that directory when it is missing, along with any directory missing above it. On Unix a new directory's name is kept in the directory that holds it, and all POSIX promises is that the name is durable once that directory has been flushed. A record is no more durable than the path to it.

In 1.6.0 `sync` flushed the directory that holds the log directory on one handle only: the one whose open had made the log directory. That left two ways to an unflushed name.

- **An open that failed.** The open makes the directory and then fails, here at its first sync. The caller opens again. That open finds the directory in place, so no sync of its handle ever flushes the directory's name.
- **A directory made above the log.** `open_segmented("data/log")` with `data` missing makes both. `sync` flushed `data`, which holds the name of `log`. Nothing flushed the directory that holds the name of `data`, and nothing had to fail for that.

Either way records were appended, synced and acknowledged in a directory that a power cut could still take away whole.

outage's strict rule for names is the POSIX one: a name is durable when its directory is synced, and not before. The test runs both workloads under it, three records each, with a power cut tried at every point. On 1.6.0 both lose the log at the first acknowledgement. The open that failed:

```text
outage: a crash state fails the check
  the check said:  1 record was acknowledged and 0 came back
  crash point:     just after operation 13 of 20 (ack #0)
  acknowledged:    1 before the crash
  rules:           512-byte blocks; a name is durable when its directory is synced
  the crash took:
    - operation 0: mkdir log (the name change did not reach the disk)
  recorded operations up to the crash:
       0  mkdir log                                    pending, LOST
       1  create log/meta.tmp                          durable
       2  write log/meta.tmp @0 +20                    dropped by the failed sync
       3  sync log/meta.tmp, which FAILED              <- the first open returns an error
       4  truncate log/meta.tmp to 0                   durable
       5  write log/meta.tmp @0 +20                    durable
       6  sync log/meta.tmp
       7  rename log/meta.tmp to log/meta              durable
       8  sync directory log
       9  create log/00000000000000000000.wal          durable
      10  write log/00000000000000000000.wal @0 +48    durable
      11  sync directory log
      12  sync log/00000000000000000000.wal
      13  ack #0        <- append_and_sync returned Ok for the first record
```

Everything inside `log` was flushed, and `log` itself was not: no operation in the list syncs the directory it is in. With a directory made above the log the report has the same shape. `data/log` and `data` are both synced, and the crash takes `mkdir data`.

1.6.1 has a fix for each, in its notes under "The name of a segmented log's directory could be left unflushed." and "Directories made above the log directory were never flushed." The first sync of every open now flushes the directory that holds the log directory, whichever open made it, and an open flushes the name of every directory it makes above the log before it does anything else that can fail. The same test passes every state of the model on 1.6.1, including every second crash during recovery.

### What it does not show

**That a log is lost on a real disk.** This was shown on outage's in-process backend and nowhere else, under the strict rule. The rule is what POSIX promises and no more. wal-db was not run for this on outage's kernel backend or on any real file system, not ext4, not XFS, not APFS, and nobody cut power. wal-db's 1.6.1 notes state the same limit, and add that ext4 and XFS are known to put a new directory's entry on disk along with the flush of a file inside it, which would hide the gap there. That was not tested here either.

In the first workload no device failed: a failpoint made the first `sync` call of the first open return an error.

It is also narrow. Segmented logs only, and the Unix code path only: on Windows wal-db flushes no directory at all, which it documents, so this finding has no rows for that code path. It takes an open that fails after it has made the directory, or a log opened under a directory that does not exist yet. A log whose directories were all there and flushed before the first open is not touched by it.

One case stays with the caller, and wal-db's docs say so: a process that stops between making a directory above the log directory and flushing its name leaves that name unflushed, and a later open cannot tell. The test does not run that case.

## The result

| Finding | wal-db | Code path | Name rule | Outcome |
|---|---|---|---|---|
| truncate_after | 1.4.0 | Windows | ordered | **fails**: `truncate_after` returned, and the reopened log holds 6 records, not 4 |
| truncate_after | 1.4.1 | Windows | ordered | passes, every state of the model |
| truncate_after | 1.4.0 | Windows | strict | fails at the first acknowledgement (not this finding, see below) |
| truncate_after | 1.4.1 | Windows | strict | fails at the first acknowledgement (not this finding, see below) |
| truncate_after | 1.4.0 | Unix | strict | passes, every state of the model |
| truncate_after | 1.4.1 | Unix | strict | passes, every state of the model |
| failed sync | 1.5.0 | Windows | ordered | **fails**: 4 records were acknowledged and 2 came back |
| failed sync | 1.6.0 | Windows | ordered | passes, every state of the model |
| failed sync | 1.5.0 | Unix | strict | **fails**: 4 records were acknowledged and 2 came back |
| failed sync | 1.6.0 | Unix | strict | passes, every state of the model |
| log directory | 1.6.0 | Unix | strict | **fails**: 1 record was acknowledged and 0 came back, in both workloads |
| log directory | 1.6.1 | Unix | strict | passes, every state of the model |

The runner prints this table from what it measured and exits 1 if any row differs.

**The strict rows on the Windows path.** The strict rule makes a created file's name durable only when its directory is synced. wal-db on Windows never syncs a directory, so under that rule its first segment's name is never durable and every version fails at the first record. That is the platform's limit, which wal-db documents, and it is why the ordered rule is the one that fits this code path. It says nothing about `truncate_after`. The failed-sync test is run under the ordered rule alone on this path, for the same reason.

**The Unix rows.** On Linux and macOS wal-db flushes the directory after a removal, and that flush covers the cut: 1.4.0 passes under the strict rule. The failed sync is not about names, and 1.5.0 fails there as it does on the Windows path. The Unix code path only compiles on a Unix host, so the runner adds these four rows there and leaves them out on Windows.

**The log-directory rows.** They are Unix rows too, and the only ones this finding has: there is no directory flush on the Windows path to get wrong. On a Windows host the runner runs nothing of this finding and prints that it left it out.

## How it is run

`src/main.rs` does four things per version, and prints each:

1. **Fetches the release.** A throwaway crate pins `wal-db = "=1.4.0"` (then the other four), `cargo fetch` downloads it, and `cargo metadata` says where cargo unpacked it.
2. **Copies it and applies the seam.** `seam-1.4.0.diff`, `seam-1.4.1.diff`, `seam-1.5.0.diff`, `seam-1.6.0.diff` and `seam-1.6.1.diff` are the whole change, and they change the same lines in every version:
   - two imports: `std::fs` becomes `outage::fs` under `cfg(outage)`;
   - one `dir.is_dir()` becomes `fs::metadata(&dir)`, because `Path::is_dir` calls `std::fs` directly and would not see the simulated disk (1.6.1 no longer has that line, so its seam is the other three changes);
   - the `cfg` on wal-db's two `sync_dir` functions gains a `windows_path` switch, so the Windows side (which does nothing) can be compiled on any host;
   - the manifest gains the `outage` dependency under `cfg(outage)`.

   Nothing else in wal-db is touched. A simulated disk can only see file calls that are routed to it, so some patch of this kind is needed for any crate that does not have the import swap built in. wal-db has it built in from 1.8.0, where `--cfg outage` and `--cfg windows_path` do what these patches do.
3. **Generates a test crate** that depends on the copy and holds the finding's test. Its manifest points `outage` at this repository.
4. **Runs the test** with `RUSTFLAGS="--cfg outage --cfg windows_path"`, and on a Unix host once more without `windows_path` under the strict rule. The third finding is run the second way only.

Everything generated goes to `cases/wal-db/work/`, or to the directory given as the first argument.

`boundary.rs` is the first finding's test: six records appended and synced, a `truncate_after` on the boundary, a check that reopens the log. `failed_sync.rs` is the second's: six records appended and synced, one sync of the run failing, the log opened again, and a check that reopens it and counts the records. `log_dir.rs` is the third's: the two workloads above, three records each, and the same check. All three ask for every state of the model and every second crash during recovery, so a pass is a pass over all of them.
