# wasp account writes

A crash case for the writes wasp makes to accounts that touch more than one
thing at once: a password reset or change that also has to end sessions,
revoke API keys, forget remembered devices and retire reset links; two-step
sign-in, which lives in nex-db and on the account page; an account an
administrator adds; a sign-up held until it is confirmed; and an account an
administrator removes, with what wasp kept beside it. This case cuts the
power after every write of those and checks that a restart finds the old
state or the new one whole, never a mix, and never a mix that grants more
than either. At each write it checks the device as written so far, up to 32
subsets of the writes still in the device's cache, and each write torn at a
block boundary: a sample of the states a power cut could leave there, not
all of them (the report says "a bounded sample"). No run so far has left a
crash point out unchecked. Up to 2000 more states a run, at most 8 at one
point, come from a second power cut while the check opens the site again,
also a sample.

The code under test is `NexAuth` and its nex-db store in
[gateway-io](https://github.com/jamesgober/gateway-io), at the commit
`Cargo.lock` pins, called the way the site and the `wasp` tool call it.

## Running it

With no power cut, anywhere:

```sh
cargo run --manifest-path cases/wasp-accounts/Cargo.toml -- dry
cargo run --manifest-path cases/wasp-accounts/Cargo.toml -- dry --sealed
```

`--stop-after N` stops the workload after its first `N` marks, as if the
site were stopped there, and checks that state. `--twice` runs the check a
second time on what its own writes left. `--short` runs a short workload:
the add, one sign-in, one key, then the removal, so most crash points fall
in the removal. `--sessions` leaves out two-step and the held sign-up, so
most fall in the commits that end sessions. `--plant entry|session|key`
writes one record of the removed account back, as a faulty removal would
leave it, and the check must fail: after the removal returned
(`--stop-after 43`; 9 with `--short`, 35 with `--sessions`), or after it
landed and the check removed and added the email again
(`--stop-after 42 --twice`; 8 or 34). `revive` opens session 5 again after
the sign-out everywhere (`--stop-after 36 --twice`; 28 with `--sessions`),
and a `session` record planted there must fail too. The workflow runs a list of these.

On a real file system over `dm-log-writes` (Linux, root or passwordless
`sudo`):

```sh
cargo build --release --manifest-path cases/wasp-accounts/Cargo.toml
cases/wasp-accounts/target/release/wasp-accounts-case kernel --fs ext4 \
  --work /tmp/wasp-accounts --mount /mnt/outage
```

`--sealed` keys the database from a master secret made for the run. The
workflow `.github/workflows/wasp-accounts.yml` runs both file systems,
plain and sealed, the whole workload and the short one. The run ends with
counts of the checks by where the crash fell, and for the removal by first
or second crash: the check writes a file first, so a state that holds it
was left by a second crash.

To run it against another gateway-io commit:

```sh
cargo update --manifest-path cases/wasp-accounts/Cargo.toml -p wasp --precise <commit>
```

## The workload

One step after another, each marked before it starts and once it returned:

1. An administrator adds `one@example.com` with a password.
2. It signs in from `10.0.0.1`, makes an API key `key-1`, remembers a
   device and gets a reset link.
3. Its password is reset, the way `wasp password` does it.
4. It signs in again from `10.0.0.2`, makes `key-2`, remembers another
   device and gets another reset link.
5. It changes its password while signed in, which opens a new session
   from `10.0.0.3`.
6. Two-step sign-in starts, then is confirmed with a code from the app.
7. Two-step sign-in is turned off.
8. `two@example.com` signs up and is held until confirmed.
9. It signs in from `10.0.0.4` and signs out with that session's token;
   signs in from `10.0.0.5` and signs out everywhere; signs in from
   `10.0.0.6` and is disabled.
10. An administrator removes the first account.

A remembered device and a reset link store nothing: the site keeps the time
in the cookie or the link. The case keeps the time in the mark and asks the
site's own rule whether it still works.

## The check

After each crash state, the site opens on what is there, and:

- **The add.** Before it returned: no account, and the email can be added
  again; or an account the account list shows, with no role or the member
  role, that takes its password and that removing removes, after which the
  email can be added again. Once it returned: the account, with the member
  role.
- **The passwords.** Exactly one of the three works, and the steps that
  returned allow it: the first until the reset returned, the second once
  the reset started and until the change returned, the third once the
  change started.
- **Everything that goes with a password.** For the password that works,
  the sessions, keys, devices and links of its own set work, as far as the
  steps that made them returned. Those of every set before it are refused:
  no session from the old address, no old key, no old device skipping the
  code, no old link. After the change, its own new session is there once
  the change returned. No session or key the workload never made.
- **Two-step.** The account page is read first, since a sign-in sets the
  page to match nex-db. Then it is whole: on (the page says on, the sign-in
  asks for a code, and the app's code works) or off (the page says off and
  the sign-in asks for none). Off until it is confirmed, on once the
  confirm returned, off once the turn-off returned, either while one was
  under way. When on after the confirm returned, one of the recovery codes
  it showed works.
- **The held sign-up.** Before it returned: no account, and the email can
  sign up again; or an account that is held or holds no role, so it can't
  post. One with no role yet is tried again: with another password it is
  refused as taken and nothing changes; with the same password it is
  finished, the same account, held, with the member role. Once it
  returned: held, with the member role.
- **The sessions' end.** A session a landed sign-out, sign-out everywhere
  or disable ended is neither listed nor taken by its token; one under way
  ends all of its sessions or none. A disabled account has no session; the
  check then enables it to go on. Before wasp's sweep runs, a session
  record outlives its session only while a disable's second commit has not
  landed (every other commit that ends sessions deletes their records in
  it); past the sweep, never.
- **The removal.** Before it returned: the account whole as above, then
  removed again by the check; or gone as a whole. Once it returned: gone.
  Gone means the account doesn't exist, the account list doesn't show it,
  the cleanup finds nothing of it left (directory entry, session, key or
  picture records), the held sign-up is as it was, and the email can be
  added again. After a second crash, the email may name the account the
  check itself added again: another id than the removed one, listed, with
  no role or the member role, opening with the first password, and
  removable; the removed account must still be gone.
- No account the directory names is left that can't be read.
- The site takes another write.

The check's own writes (an add or sign-up tried again, a remove, a code used)
are where a second power cut falls, and the check is run again on what that
leaves.

## What it does not cover

- The HTTP side: the forms, the cookies themselves, the `410` for a used
  link. The case asks the same calls the site's handlers ask.
- How long a reset link lasts: the check runs long after the workload, so
  it asks only whether the link was made after the secrets last changed.
- The WebSockets and open requests that end when a session or key is
  revoked: those live in memory and a power cut ends them anyway.
- Chat files, conversation deletes, content fields, pictures, originals
  and submissions.
- Disks that drop flushes.
