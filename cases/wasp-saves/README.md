# wasp content saves, several writers at once

A crash case for the way wasp stores content saves. When several editors
save at the same moment, wasp gathers the saves that are waiting into one
nex-db commit (up to 64 saves or about 4 MiB) and tells each editor the
save is done only after that commit returns. This case cuts the power after
every write of that and checks what a restart finds. At each write it
checks the device as written so far, up to 32 subsets of the writes still
in the device's cache, and each write torn at a block boundary: a sample of
the states a power cut could leave there, not all of them (the report says
"a bounded sample"). No run so far has left a crash point out unchecked. Up
to 2000 more states a run, at most 8 at one point, come from a second power
cut while the check opens the site again, also a sample. The ext4 run with
the child writer is split into shards (below) that together check every
state that sample plans, with no budget cutting it short.

The code under test is `Content::save` and the nex-db content store in
[gateway-io](https://github.com/jamesgober/gateway-io), at the commit
`Cargo.lock` pins.

## Running it

With no power cut, anywhere:

```sh
cargo run --manifest-path cases/wasp-saves/Cargo.toml -- dry
cargo run --manifest-path cases/wasp-saves/Cargo.toml -- dry --sealed
```

On a real file system over `dm-log-writes` (Linux, root or passwordless
`sudo`):

```sh
cargo build --release --manifest-path cases/wasp-saves/Cargo.toml
cases/wasp-saves/target/release/wasp-saves-case kernel --fs ext4 \
  --work /tmp/wasp-saves --mount /mnt/outage
```

`--writers N` sets how many write at once (default 8). `--sealed` keys the
database from a master secret made for the run. The workflow
`.github/workflows/wasp-saves.yml` runs both file systems, plain and sealed,
with each writer.

A run whose crash states take longer to check than one machine or job has
can be split. `record` runs the workload on the logged device once and keeps
the device's log, the acknowledgements and the number of crash states in a
directory. `shard --index K --of N --from DIR` checks crash state `i` of
that log when `i % N == K`, each with its share of the `--second` states, so
the N shards together check every state `kernel` would, each once:

```sh
wasp-saves-case record --child "$EXE" --acks 100 --fs ext4 \
  --work /tmp/wasp-saves --mount /mnt/outage --out /tmp/record
wasp-saves-case shard --child - --index 0 --of 6 --from /tmp/record --fs ext4 \
  --work /tmp/wasp-saves --mount /mnt/outage
```

With `shard`, `--child -` picks the child writer's check; the child does not
run again. CI splits the child writer on ext4 this way into six shards, and
a last job checks that all six ran over the same states and that the states
they checked add up to the record's.

To run it against another gateway-io commit:

```sh
cargo update --manifest-path cases/wasp-saves/Cargo.toml -p wasp --precise <commit>
```

## The workload

Eight writers, each with its own posts, make six saves each in step:

1. a new post `a`
2. a new post `b`
3. an edit of `a`
4. `b` renamed to `c`: in the store that is a new entry and a removal, and
   both belong to one save
5. a new post `d`, 200 KB for half the writers and 60 KB for the rest, so a
   commit spans many blocks
6. an edit of `d`

Every save of a round is marked as tried before any of them starts, so they
reach wasp together and share commits. A thin layer over the store notes
which saves each shared commit holds, then passes the commit on unchanged.
The workload fails if no commit held two saves.

## The check

After each crash state the database is opened again, which recovers it, and
the content is loaded:

- Every post is whole: its title, summary, body and date are exactly those
  of one save its writer made, and that save went to that post.
- Every save that returned is there.
- The save a writer had under way is there whole or not at all. For the
  rename that means `c` there and `b` gone, or `b` still there and no `c`.
- A shared commit is all there or none of it is, and all of it once it
  returned.
- The site opens on what is there and takes another save.

## gateway-io's own writer

`--child EXE` runs a second workload: gateway-io's own test
`kill_mid_batch_child`. `EXE` is the `nex` test binary of the `wasp` crate
at the same commit:

```sh
cargo test --release -p wasp --features store-nex --test nex --no-run
```

The child saves from eight threads, one post at a time: each post first
as `One`, every other one again as `Two`, and every third one renamed
from `c<thread>-<k>` to `r<thread>-<k>` as `Moved`. It prints each save
once it returned. The workload marks each line it reads, then kills the
child after `--acks` of them (default 200) while saves are still under
way. CI runs it with `--acks 100`. After each crash state:

- Every post is one save whole: `One`, `Two` or `Moved`, title and body
  together.
- A renamed post is under its new slug or its old one, never both.
- Each thread's posts are exactly what its first saves leave, in order,
  and at least as many saves as it printed. So every save it printed is
  there, an edit it printed is there as the edit, a rename it printed
  leaves only the new slug, and nothing is missing in between.
- A save there that the child never printed is allowed: the cut can fall
  between the commit and the print.
- The site opens on what is there and takes another save.

This workload can't see which saves shared a commit, so the case's own
writers are the ones that check that.

## What it does not cover

- Saves of the same post by two writers at once. Each writer here has its
  own posts.
- A commit that fails and is retried one save at a time. The workload stops
  if one fails.
- Publishing at a set time, the search index, and the pages built from the
  content. Only what the store holds is checked.
- Disks that drop flushes. The device here keeps what it was told to flush.
