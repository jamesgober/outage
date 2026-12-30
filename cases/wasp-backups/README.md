# wasp backups

The crash scenario of wasp's backup passes (`back_up_once` in
`crates/wasp/src/backup.rs` of jamesgober/gateway-io), run on outage's
kernel backend. It is not part of the outage crate.

## The workload

A site with a database, the originals of one realm (sealed with
`--sealed`, the database keyed from the same master secret) and its audit
file. Each round makes an account, a post and an original, with a line in
the audit file after each. A backup pass goes into `backup/` the way the
running site makes one: the folder marked as running, the database's
backup (a new base, or the commits since), the audit files, the originals'
files and their check against SHA-256, the finished mark, then pruning of
old copies set aside.

How the folder starts (`--from`):

- empty (the default): a round, then three passes with a round before
  each of the next two.
- `old`: a round and a pass, its marks taken away, as a release before
  marks left its backup (the same nex-db wrote it, so nothing else
  differs). Then a round and the first pass that finds it.
- `unreadable`: the same, with one of the backup's base files taken out:
  nex-db can't read it and says so as a file it can't read, not as damage
  (the workload checks that). wasp counts a file missing from a backup as
  damage, so the first pass after it puts it aside as
  `nex.<time>.unreadable` and begins a new base.
- `aside`: a round and a pass, then five copies of its backup set aside:
  `nex.100.old` with its finished mark (whole), `nex.200.old` noted as
  finished but not known to be whole, and `nex.300.old` to `nex.500.old`
  with no marks. Then a round and a pass, whose prune removes
  `nex.300.old`.
- `restore`: a round and a pass, a round and a pass, the site closed, then
  `wasp restore` of the backup into `restored/` beside it on the same
  device.
- `stop`: a round and a pass, a round and a pass, then the site run as wasp
  runs it: the database's close started first, so it stops last, then the
  backups, whose start pass finishes. Two more rounds, then the stop. Each
  file read of the stop's own pass waits until the stop's time for backups
  has run out (wasp's `STOP_TIME` less `STOP_RESERVE` and `CLOSE_RESERVE`),
  so the stop cuts the pass short at the next file, as it cuts one that
  outlasts its time. The workload checks that the running mark stays, the
  pass isn't counted as a failure, the status says a restore goes back past
  it, the database closes in the stop, and the stop ends within
  `STOP_TIME`.
- `upgrade`: sealed only. An earlier build of wasp (`earlier/`, this
  same source built on that build and nex-db 0.9.55, given by `--earlier
  EXE`) makes the site: a round, a finished pass, another round, and the
  clean close. Then `wasp db upgrade --reauthenticate` on this build, which
  must accept the database. Then the site opens, and its first pass must
  check the old backup, mark it and put it aside as
  `nex.<time>.before-upgrade` before it finishes a new base. A round, a
  second pass, the close. The check of this start is its own; see "The
  upgrade" below.
- `upgrade-stop`: the same up to the upgrade step. Then the site runs as
  wasp runs it, and its first pass after the upgrade runs beside the start,
  as it does for a pass that reads a large old backup whole. Once that pass
  has made its database step and reached its files, the stop comes, and
  each file read waits until the stop's time for backups has run out, so
  the stop cuts the pass short. The workload checks that the running mark
  stays, the pass isn't counted as a failure, the database closes in the
  stop, and the stop ends within `STOP_TIME`.
- `upgrade-back`: the same as `upgrade` up to the first pass after it and a
  round. Then the site closes, and the earlier build is put back on it, as a
  rollback does: it opens the site, makes a round, runs a pass into the
  same backup folder, and closes. Then `wasp db upgrade --reauthenticate`
  again, which must accept the database again, and a third pass on this
  build, which must leave two copies from before an upgrade: the backup
  the earlier build added to is the second.

A power cut falls after every write, sync and rename of all of it. At each,
the check runs on the device as written so far, up to 32 subsets of the
writes still in the device's cache, and each write torn at a block
boundary: a sample of the states a power cut could leave there, not all of
them (the report says "a bounded sample"). No run so far has left a crash
point out unchecked. Up to 2000 more states a run, at most 8 at one point,
come from a second power cut while the check opens the site again, also a
sample.

## The check

Every crash state is checked in two legs.

The site's own data first: every item made is there whole (an original
with its file, read back against its SHA-256), the one under way there or
not, and nothing else.

**The restore leg**, on the backup folder exactly as the cut left it:
`wasp restore --verify`, then `wasp restore` into a new folder off the
device.

- Neither changes the folder, and the two agree. nex-db's `LOCK` and
  `synced` files, which a restore from a backup writes in it today, are
  counted when they change; with `--read-only-restore` any change fails.
  `--plant blob-tmp` leaves a file in a store copy's `tmp/`, as a copy cut
  short does: the check passes only if the restore leaves it there.
- With no pass finished, a restore may refuse; when the newest pass was cut
  short, with its "no backup before it ran to its end" message, and it
  leaves no database behind. A restore of the unreadable backup from
  before marks fails while nex-db copies it, and may leave part of a
  database in the new folder: counted, not failed. With `--strict-restore`
  (the workflow runs it) that fails too, and so does a refusal that leaves
  anything at all in the new folder.
- Else it restores a finished pass, the one the folder's newest finished
  mark names: the newest pass that returned finished, or the one under way
  once its mark landed, never one cut short before that. The restored site
  opens and holds every item made before that pass began, each whole, and
  nothing never made.
- Once a pass has finished whole, no restore says "not known to be whole".
- `wasp account cleanup`, then `--clear`, run on what it restored, and
  leave nothing to clear.

**The start leg**: the site opens again and runs its next pass, which must
finish. `--verify` of the folder is then clean, and a restore goes to that
pass's commit and holds every item the site holds; cleanup runs clean on
it. With `--from unreadable`, while the old backup is still in place and
has not failed a read yet, that pass fails reading it, and the one after
must finish.

In every state, before and after the start leg:

- a backup set aside as `nex.<time>.unreadable` holds what the old backup
  held: nothing was written into it, and it is never removed; the old
  backup is always somewhere in the folder.
- each copy set aside is there as it was, or gone; and gone only when a
  prune may remove it: `nex.100.old` once a newer copy known to be whole is
  set aside, `nex.200.old` once a newer one with a finished mark is, any of
  them once two newer copies are. (A pass after a crash may find the
  database's log moved past the backup, set it aside as `nex.<time>.old`
  and begin a new base; that copy is newer than all five.)
- a copy known to be whole is always left, the folder's own or one set
  aside.

The check's own writes (the start leg's pass) can be cut by a second power
cut; the check then runs again on what that left, and a restore may also
go to that pass once its mark landed.

## Two refusals and a write the check counts

- A pass cut short before it wrote any mark, with the newest finished copy
  set aside beside it as `nex.<time>.old` (a new base cut short): the
  restore refuses and names that copy. That's taken only when the refused
  restore and its check changed nothing, in the backup or the new folder,
  both messages name that copy by its path with the `wasp restore` command
  for it, and the copy, checked and restored
  by its path, is whole: at the newest finished pass's commit (or a newer
  one whose mark landed), with every item that pass held, every file and
  the audit file. A copy of an older pass left alone means wasp lost the
  newer one. Any other refusal of a folder
  with a finished pass fails. `--plant aside-cut` makes that state and must
  pass; `aside-no-good` and `aside-missing-file` take the copy's mark or
  one of its files away and must fail, and `aside-older` (with `--from
  aside`) leaves only pass 0's copies beside a cut base after pass 1 and
  must fail.
- A restore or its check that changes the backup's log (nex-db 0.9.55
  cuts a torn record off its end) is counted, with the bytes it cut, only
  with each log file afterwards an exact prefix of what it was, the
  restore point the same, and a copy of the folder as it was restoring to
  the same database as the folder now; with a running mark left by a pass
  a crash cut, that database must be the newest finished pass. (No pass is
  under way then: the check runs none.) Anything else fails,
  and with `--read-only-restore` every change does. A log file written
  back with the same bytes at a new time is counted apart from one cut
  short (the fingerprints read bytes only, so this compares times).
  `log-rule` tries the
  rule: a torn record's bytes cut off the end are counted, also with a
  running mark left over; a byte changed in the middle, a longer file, a
  cut into the last whole record, and a left-over mark with a newer
  finished pass fail.

## A restore cut part way

With `--from restore`, once the restore began, each state is checked on the
folders as the cut left them:

- The backup holds what it held when the restore began (a cut of its log's
  end is counted on the terms above).
- The new folder's database is there whole or not at all. When it is
  there, so are the master secret (sealed), every audit file and every
  file sent in chat the backup holds, byte for byte, and the site opens at
  the last pass's commit with every item made before it, each original
  whole.
- With no database there and the restore's own folder
  (`nex.restoring-<time>`) left beside it, a start refuses, naming that
  folder, and makes no database.
- With no database there, a second restore into the same folder works,
  keeps what the first moved in, and gives the same whole folder.
- Once the restore returned, the database is there.

`--plant restore-left` at `--stop-after 19` leaves a restore cut after it
moved the audit file and the master secret in, with its own folder and the
database in it: the check must pass. `restore-torn-audit` does the same with
the audit file torn, `restore-half-db` takes a file out of the restored
database and `restore-no-key` its master secret: each must fail.

## Restores beside a running pass

`race` runs 6 rounds. Each makes an account, 300 originals of 4 to 36
kilobytes and 120 posts of 24,000 bytes (some megabytes of log), then runs
one pass while four other threads work on the same folder. One restores
while the database's backup is written; two restore and one checks with
`--verify` while the new files are copied. Each pass takes seconds.

- Each pass must finish whole, and a restore after it go to its commit and
  hold everything the site holds, every original's file whole.
- A restore during the pass that works must go to a finished pass, the
  last one or this one, and hold what that one held.

Every restore and check is counted by the part of the pass it began in.
A pass takes the folder's lock (`BACKUP-LOCK`) before it writes its running
mark, and a restore or check takes it too: one begun while a pass writes
waits for it up to 30 s, then refuses, and a pass begun while a restore or
check reads is skipped, the next one trying again. Readers begin only once
their part of the pass has begun, so they wait rather than have the pass
skipped; a skipped pass and a refusal after 30 s are counted apart and
printed. A restore that fails or comes back short at the log's end, which
nex-db 0.9.55 alone allowed, fails with `--strict-race`.

Such a restore can do worse: open the log while a record is part written,
cut that record off, and leave the pass to write on past the cut. The pass
reports success; from then on the backup neither restores nor takes the
next pass, which puts it aside as `nex.<time>.unreadable` and begins a new
base. Chance finds that rarely, so `held` forces it every time. `strace`
stops pass 2 (`SIGSTOP`) as it begins one of its writes into the backup's
log (a first run without the stop counts the writes, so the stop falls in
the middle of the pass). While it is stopped, the record's last 100 bytes
are taken off, as a restore reading during that write sees it, and a
restore begins in a process of its own, also under `strace`. Nothing after
goes by a clock: the restore is seen waiting when it first finds the
folder's lock taken, and seen ending when it exits. It is done twice. Once
the pass goes on as soon as the restore is seen waiting, and the restore
must be let in when the pass ends and be whole at pass 2. Once the pass
stays stopped until the restore ends, and the restore must refuse, saying
it waited, its folder left empty. Either way nothing may be cut, the bytes
go back before the pass goes on, pass 3 begins only once the restore has
ended, and passes 2 and 3 must add to the backup as usual, with `--verify`
clean and the folder restoring whole. Without a lock the restore never
waits: it cuts the record, and pass 3 begins a new base. A step not seen
within 15 minutes ends the test with exit code 2, saying it proves
nothing; so does a restore let go on that still refused because the rest
of the pass outlasted its wait.

`held --restore` stops a restore (`SIGSTOP` from `strace`) at its first read
of the log and runs three passes beside it. The first two must be skipped
(`Pass.skipped`, saying the folder is being read by a restore or a check)
and not counted; the third is a failure, counted once and said as three
passes in a row skipped. None may change anything in the folder, its
running mark included; the lock file is the one file a pass may make. Then
the restore goes on and must be whole, and the next pass adds to the
backup as usual, the failures back at 0. Both need `strace` and run on
Linux.

`--plant aside-unreadable` leaves a new base cut short beside the only
finished copy, set aside as `nex.100.unreadable` with its log damaged in the
middle, as such a restore leaves it. Restore and `--verify` must refuse,
change nothing, and name that copy.

With `--from old` and `--from unreadable`, the workload says it is taking
pass 0's mark away (naming the base file `unreadable` will take out) before
it does, and says it is taking that file out before it does. The check lets
the mark be gone only after the first, and the file only after the second;
a mark gone without its word is a mark the cut lost, and fails.
`--plant old-window` at `--stop-after 10` (or 11) leaves them gone after
their words: the check must accept it. `--plant mark-lost` at
`--stop-after 9` takes the mark away before: the check must fail it.
## An old backup nobody read

At `--from old --stop-after 10` (or 11) and `--from unreadable --stop-after
11`, three plants take pass 0's mark away (and the base file, unreadable) as
the workload said, so the old backup is one nobody has read, then leave a
way the next pass might go on without reading it. A finished backup nobody
read must never look good; the one that reads ends in a plain, clean
backup, and before the next pass a restore still goes to pass 0.

- `reading-left`: the folder a first read restores into left beside it, as
  a stop while reading leaves it.
- `no-room`: too little room on the file system for the read (DIR on a
  small file system, with `--big-old`, whose first round makes a backup far
  larger than what a pass adds). The pass must fail, moving and marking
  nothing; the pass after it, with room, must end clean.
- `running-left`: a running mark left beside the old backup, as a pass that
  went on without reading it would leave. wasp itself can't make that state
  (it writes a running mark only over an old backup it has read and noted);
  a rollback to a build without marks could, and the roll kit renames the
  running mark away for that. To wasp it looks exactly like its own first
  base cut short, so it skips the read there. Only here may a restore of
  the old backup that reads refuse it, naming it as cut short and leaving
  nothing, and a pass refuse it. For the one that doesn't read, what the
  next pass does is printed as a known limit, neither a pass nor a failure.
  The crash jobs stay strict: one that ends with a running mark, no finished
  mark and the old base fails.

- `log-gone` (`--from old --stop-after 10`): the database compacted, its
  backup made anew in place of pass 0's (trimmed, its log cut back to a
  checkpoint) with no marks, and the content store's first log file taken
  out of it. nex-db restores it, and the restored database doesn't open.
  Before any pass a restore must refuse it, naming the damage, and leave
  nothing, never a database that doesn't open; after the next passes a new
  base stands beside it, set aside untouched, and `--verify` is clean.

After the next pass, the unreadable old backup is taken only set aside
untouched beside a new base whose `--verify` is clean, or with no plain
finished mark while `--verify` and a restore both refuse it.

## Stops cut by SIGKILL

`kill` runs the `--from stop` site in a child process and stops it the way
a host stops wasp: a SIGTERM, a second one a second later, and a SIGKILL
20 s after the first if it is still running. The child writes each
acknowledgement to a file as it goes.

1. One stop runs to its end. It must end within `STOP_TIME`, with the pass
   cut short and not counted as a failure, and the database closed in the
   stop. Its trace (`strace`) counts the writes after the SIGTERM.
2. Then one stop for each of those writes (or a spread of `--points N` of
   them), with a SIGKILL sent as soon as that write is seen in the trace.
3. Then one stop whose pass hangs in a file read past the 20 s SIGKILL.

Each state a stop leaves goes through the same check as a power cut's,
with the child's acknowledgements. On top of that, the site's record of its
last run may say it stopped cleanly only if the database's `CLOSED` record
is there. A stop that ends on its own must end with exit code 0, and so must
the site inside the child, by its own exit code. When the stop makes no pass of
its own (the status counts a skip, or the log says there was no stop
backup or no time left for one), the backup folder must be byte for byte
as it was before the stop (bar `sync.probe`, the file a stop and a pass
time one sync with, which nothing restores from, and `STOP-SKIPPED`), with
no running mark and the database closed all the same. `STOP-SKIPPED` must
then count one more stop in a row than it did before the stop, and so must
a next start's stop that makes no backup of its own; the next start's pass must then finish, the restore must
reach the database's position with everything acknowledged before the
stop, and the restore's age must fall. With `OUTAGE_STOP_PASS=required`
(a fast disk) a stop that makes no pass of its own fails. A stop
the 20 s SIGKILL ends fails, and the state it left is checked all the
same. Exit code 2 means a step timed out and the test
proves nothing. It needs `strace` and runs on Linux.

`kill --from upgrade-stop --earlier EXE` does the same with the `--from
upgrade-stop` site, and the first SIGTERM comes as soon as the first pass
after the upgrade has begun. So the SIGKILLs fall in that pass's database
step too, not only in its files and the close. `--first-only` runs only
the stop that runs to its end. With `--in-db-step` that stop must come
while the pass is still in its database step, where it checks the old
backup, or the run proves nothing. `--after-stop CMD` runs a shell command
once each stop has ended, before what it left is checked. `--then-restart`
goes on from what the first stop left, on copies of it: the next start,
stopped once, which must close the database in its stop (and after a clean
first stop, open it without copying its folder); then that start's open of
the database, cut by a SIGKILL at each write (or a spread of `--points N`
of them), each state checked as a power cut's. The next start makes passes
of its own that no acknowledgement records, so the check of what its stop
left also lets a restore go to the folder's finished mark when that mark
names the database's position once it opened, no lower than the last
finished pass before the stop, and the restore must still hold every item
acknowledged before the stop. With `OUTAGE_PLANT_RESTART=mark-ahead` that
check first moves the mark one commit past the database's, and must fail.
With `OUTAGE_FILL_MB=N` the new site first gets about N MB of posts
that no item makes, so the database is nearer the size of a real one
(3 gives a backup of about 14 MB, 76 about 150 MB); the checks leave
those posts out.
`--term-after MS` sends the
first stop's SIGTERM that long after the site is ready, so the stop falls
further along the pass. `--after-upgrade CMD` has the first stop's child
run a shell command once the upgrade step has ended, before the site
opens.

`kill --from upgrade-step --earlier EXE` sends no stop. The earlier build
makes the site in the child, then `wasp db upgrade --reauthenticate` runs,
with its start and end marked in the trace. The first run goes to its end
and counts the writes in the step; then one run for each of them (or a
spread), with a SIGKILL as soon as that write is seen. Each state goes
through the same check as a power cut's, which starts with the step again
as an operator would run it.

## The upgrade

With `--from upgrade`, on each state:

- Cut before the upgrade step ended: `wasp db upgrade --reauthenticate`
  runs again. When it refuses, the earlier build opens the site and stops
  it, then the command runs again. Either way it must end with the
  database accepted.
- The site opens on this build with every item made, whole.
- With the old backup still in place: every file the earlier build wrote
  there is unchanged, and a restore of the backup folder refuses it. Not
  yet marked, the refusal says it was started before an upgrade, and it
  restores whole on the operator's word (`--trust-unmarked-copy`).
  Marked, by a pass cut after the mark and before the copy was put aside,
  the refusal says it is the copy from before the upgrade and names its
  own folder, and it restores whole from there with its mark.
- With it put aside: the copy restores whole with its mark and the master
  secret. Before a pass since has finished, a restore of the backup folder
  restores whole or refuses and names that copy. Once pass 1 has returned,
  it must be put aside, and the backup folder restores whole.
- The next pass finishes. It leaves no `NEEDS-A-PERSON` and no copy put
  aside as unreadable, and it leaves one copy from before the upgrade,
  which restores with its mark. The backup folder restores whole with every
  item the site holds.

The earlier build's own writes, before its clean close, promise nothing
and are only counted.

With `--from upgrade-back`, from the earlier build's run on the site onward,
the check goes forward again first: the upgrade step as above (the
earlier build's start and stop first when it refuses). The round the
earlier build made must be there whole once it closed. There may be two
copies from before an upgrade, and each restores with its mark. With the
backup marked in place, a restore of the folder refuses it and names its
own folder. With the backup the earlier build added to in place, unmarked,
the refusal says it was started before an upgrade, and it restores on the
operator's word with every item the last pass before it saw. After the
next pass there are one or two copies from before an upgrade: two once
the earlier build added to the backup.

`--plant upgrade-marked` at `--stop-after 6` marks the old backup where
it is, as a pass cut after the mark leaves it: the check must accept it,
and the next pass puts the copy aside.

Its power-cut jobs run with `--keep-going`: a state that fails the check
is noted and the run goes on to every other state, then fails, with each
kind of failure in the report by where its cuts fell. The counts say
where each check's cut fell: in which step, inside the upgrade step
whether its record was written and the database accepted, and whether
the old backup was in place, marked or put aside.

## Running it

With no power cut:

```sh
cargo run --manifest-path cases/wasp-backups/Cargo.toml -- dry
cargo run --manifest-path cases/wasp-backups/Cargo.toml -- dry --sealed --from unreadable
```

`--stop-after N` stops the workload after its first `N` marks and checks
that state. `--twice` runs the check a second time on what its own writes
left. `--plant half-good` takes a base file out of the finished backup,
marks the folder as running and writes a finished mark at its last commit:
the restore must refuse it. `--plant missing-file` takes the backup's copy
of an original out: `--verify` must refuse the folder. The workflow runs both.

On a real file system over `dm-log-writes` (Linux, root or passwordless
`sudo`, the `dm-log-writes` module):

```sh
cargo build --release --manifest-path cases/wasp-backups/Cargo.toml
cases/wasp-backups/target/release/wasp-backups-case kernel --fs ext4 \
  --work /tmp/wasp --mount /mnt/outage --sealed --from aside
```

`--from upgrade`, `upgrade-stop` and `upgrade-back` need the earlier build
too, by its full path:

```sh
cargo build --release --manifest-path cases/wasp-backups/earlier/Cargo.toml
cases/wasp-backups/target/release/wasp-backups-case kernel --fs ext4 \
  --work /tmp/wasp --mount /mnt/outage --sealed --from upgrade \
  --earlier "$PWD/cases/wasp-backups/earlier/target/release/wasp-backups-earlier"
```

Each run prints outage's count of crash states, the count of first-crash
states told apart by what their files hold, and by where the first crash
fell: the states told apart, the first-crash checks run (outage may check
one state more than once), and the checks after a second crash. Then how
many passes set the backup aside and began a new base, in the workload and
after a crash, and the bytes of each new base; and what the restore leg
found.

With `OUTAGE_KEEP=DIR`, the `--from upgrade` checks keep what a failing
check ran on, for a closer look after the run: before each check the
state is copied as the cut left it, with notes (what was acknowledged,
the commit each backup copy's mark names, the database's commit once
open, the next pass's outcome, every file in the site's folder). A check
that fails keeps its copy as `DIR/failed-N`, and after a second crash the
state the first crash left as `DIR/failed-N-first`, three at most for each
place a cut fell.
`DIR/passes.txt` counts the checks' next passes by outcome. Nothing of it
goes to the output. `pass DIR [K]` opens a site, makes a round of items
from item `K` when given, runs one pass and closes, to run a kept state's
next pass again by hand.

`log FILE` lists every entry of a `dm-log-writes` log: writes, FUA
writes, flushes, discards and marks, with their offsets and lengths.

The workflow takes `only` and `fs` to run one start on one file system;
`first` to stop at the first failing state, with the kit's whole report
(otherwise the upgrade starts check every state and count the failures);
and `keep` to keep the states of failing checks as above, with the
device's log listed and the images left in the work folder, sealed like
the report of a failure, for a day.
