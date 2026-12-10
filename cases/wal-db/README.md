# wal-db: two findings, rerun against the releases they are about

Two findings outage made in [wal-db](https://crates.io/crates/wal-db), my own write-ahead log, each rerun here against the release that had it and the release that fixed it. All four releases come from crates.io, pinned by version.

| Finding | Has it | Fixed in |
|---|---|---|
| [A truncation that no flush made durable](#a-truncation-that-no-flush-made-durable) | 1.4.0 | 1.4.1 |
| [Records acknowledged after a failed sync](#records-acknowledged-after-a-failed-sync) | 1.5.0 | 1.6.0 |

```bash
cargo run --manifest-path cases/wal-db/Cargo.toml
```

It needs `cargo`, `git` (for `git apply`) and the network the first time. It takes a few minutes, most of it compiling.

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

The runner prints this table from what it measured and exits 1 if any row differs.

**The strict rows on the Windows path.** The strict rule makes a created file's name durable only when its directory is synced. wal-db on Windows never syncs a directory, so under that rule its first segment's name is never durable and every version fails at the first record. That is the platform's limit, which wal-db documents, and it is why the ordered rule is the one that fits this code path. It says nothing about `truncate_after`. The failed-sync test is run under the ordered rule alone on this path, for the same reason.

**The Unix rows.** On Linux and macOS wal-db flushes the directory after a removal, and that flush covers the cut: 1.4.0 passes under the strict rule. The failed sync is not about names, and 1.5.0 fails there as it does on the Windows path. The Unix code path only compiles on a Unix host, so the runner adds these four rows there and leaves them out on Windows.

## How it is run

`src/main.rs` does four things per version, and prints each:

1. **Fetches the release.** A throwaway crate pins `wal-db = "=1.4.0"` (then the other three), `cargo fetch` downloads it, and `cargo metadata` says where cargo unpacked it.
2. **Copies it and applies the seam.** `seam-1.4.0.diff`, `seam-1.4.1.diff`, `seam-1.5.0.diff` and `seam-1.6.0.diff` are the whole change, and they change the same lines in every version:
   - two imports: `std::fs` becomes `outage::fs` under `cfg(outage)`;
   - one `dir.is_dir()` becomes `fs::metadata(&dir)`, because `Path::is_dir` calls `std::fs` directly and would not see the simulated disk;
   - the `cfg` on wal-db's two `sync_dir` functions gains a `windows_path` switch, so the Windows side (which does nothing) can be compiled on any host;
   - the manifest gains the `outage` dependency under `cfg(outage)`.

   Nothing else in wal-db is touched. A simulated disk can only see file calls that are routed to it, so some patch of this kind is needed for any crate that does not have the import swap built in.
3. **Generates a test crate** that depends on the copy and holds the finding's test. Its manifest points `outage` at this repository.
4. **Runs the test** with `RUSTFLAGS="--cfg outage --cfg windows_path"`, and on a Unix host once more without `windows_path` under the strict rule.

Everything generated goes to `cases/wal-db/work/`, or to the directory given as the first argument.

`boundary.rs` is the first finding's test: six records appended and synced, a `truncate_after` on the boundary, a check that reopens the log. `failed_sync.rs` is the second's: six records appended and synced, one sync of the run failing, the log opened again, and a check that reopens it and counts the records. Both ask for every state of the model and every second crash during recovery, so a pass is a pass over all of them.
