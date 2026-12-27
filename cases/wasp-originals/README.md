# wasp originals

The crash scenario of wasp's originals store: the photos and videos a site keeps byte for byte, under the SHA-256 of their bytes (`crates/wasp/src/originals.rs` in [jamesgober/gateway-io](https://github.com/jamesgober/gateway-io)). It runs wasp's own code, unchanged, on a real file system, and cuts the power after every write. At each write it checks the device as written so far, up to 32 subsets of the writes still in the device's cache, and each write torn at a block boundary: a sample of the states a power cut could leave there, not all of them (the report says "a bounded sample"). No run so far has left a crash point out unchecked. Up to 2000 more states a run, at most 8 at one point, come from a second power cut while the check opens the store again, also a sample.

Not part of the outage crate. `Cargo.lock` pins the gateway-io commit it is about.

## Running it

With no power cut, on any system:

```sh
cargo run --manifest-path cases/wasp-originals/Cargo.toml -- dry
cargo run --manifest-path cases/wasp-originals/Cargo.toml -- dry --sealed
cargo run --manifest-path cases/wasp-originals/Cargo.toml -- dry --passes
```

`--passes` runs the second workload, about backup passes that don't finish whole. `--stop-after N` stops the workload once it has pushed `N` marks, and checks what that left.

On outage's kernel backend (Linux, root or passwordless `sudo`, the `dm-log-writes` module):

```sh
cargo build --release --manifest-path cases/wasp-originals/Cargo.toml
cases/wasp-originals/target/release/wasp-originals-case kernel --fs ext4 \
  --work /tmp/wasp --mount /mnt/outage [--sealed] [--passes] [--subsets 32] [--second 2000]
```

Against another gateway-io commit:

```sh
cargo update --manifest-path cases/wasp-originals/Cargo.toml -p wasp --precise <commit>
```

The workflow `.github/workflows/wasp-originals.yml` runs both workloads, with no power cut and on ext4 and XFS, plain and sealed, and takes the commit as an input.

## The workload

A site's originals as wasp opens them at boot: nex-db for the records, the blob folder `blobs/users.originals`, and the store over both. `--sealed` is a site with a master secret: the files sealed and the database keyed from the same secret, made new for the run.

1. A, B, C and G put.
2. A put again (the same bytes: no new record).
3. B deleted, put again (which brings it back), deleted again, restored.
4. C and G deleted. G is never put again.
5. F's bytes kept as a file no record names, as a put cut short after its file leaves one.
6. A backup, through the same pass a site's backups run (`wasp::backup::back_up_once`): the folder marked, the database, the new files copied, each original checked in the copy, the folder marked finished, then files the site no longer has dropped from the copy.
7. D and E put.
8. The clock moved past both graces, and the sweep: C's and G's records and files removed, and F.
9. C put again: a new record and a new file.
10. A second backup, which adds to the first.

The originals are 3 KB to 300 KB, so a write torn at a block boundary can land inside one.

## The backup passes workload

1. A and B put, and a backup that finishes whole.
2. H put, and a pass that can't read H's file, as a permission or a bad sector would stop it: it runs to its end, notes its last commit and H's file in `nex.ended`, and `backup_failures` counts it.
3. A pass that finishes whole, which takes the counter back to 0.
4. Three times: the backup put aside as `nex.<n>.old`, with its finished point inside it (`nex.good`), then a pass that can't list the files at all: it runs to its end, names the whole store as `users.originals/*` in `nex.ended`, and `backup_failures` counts it.
5. Once more the backup put aside, and a pass that finishes whole, after which old backups set aside are pruned. The one with a finished point must still be there.

wasp puts a backup aside when the database's log has moved past it. A database this small never trims its log, so the workload makes the same moves itself; pruning and restoring are wasp's. The files are read for the backup through a thin layer over the site's folder that refuses the one file, or the listing, on the passes that need it.

## The check

On each crash state the site opens again the way wasp opens it at boot, then:

- Every original whose `put` returned is there with its SHA-256, size and type, and reads back byte for byte, unless a later delete or the sweep of a deleted one was acknowledged. An attempted change allows either state.
- Delete marks follow the same rule. A deleted original's file is still there and right.
- `Originals::check` over every record finds nothing missing or damaged.
- Every file under a final name is one of the originals put, whole. Nothing is left in `tmp/` or set aside once the store is open.
- Where the backup folder holds a database, the position `wasp db log-cut` compares with is the last commit it holds, restored apart to check, and never older than the finished or ended point the folder names.
- The backup folder restores into a new folder, as `wasp restore` does, to the point its marks name. Every record there has its file, whole, but the files the backup says it lacks, and `wasp backup verify` agrees and says what it lacks. A finished backup still holds what it held. A folder still marked as holding a backup being made (`BACKUP-RUNNING`), with no backup before it finished, may refuse to restore instead.
- Once a backup has finished, one always restores: the folder, or when it refuses, the newest backup set aside with a finished point of its own.

A second power cut during the check's own writes (the database's recovery, the store emptying `tmp/`) is tried too, up to `--second` states.

Each run prints how many checks ran after each mark the workload pushed, and inside a put, how far it got: nothing yet, a temporary file only, the file with no record, or the file and its record.

## What it does not cover

- Several puts, deletes or sweeps at once. The workload is one thread.
- The audit file the sweep writes to. wasp writes it from a thread of its own, which this workload does not start. For the same reason the backup copies no audit files.
- A disk that loses flushed writes, or reorders them past a flush.
- Remote blob stores. Only the files on disk.
