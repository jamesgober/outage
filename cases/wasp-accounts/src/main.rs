//! The crash scenario of wasp's account writes, run on outage's kernel
//! backend.
//!
//! ```text
//! wasp-accounts-case dry [--sealed] [--stop-after N] [DIR]
//! wasp-accounts-case kernel --fs ext4|xfs --work DIR --mount DIR [--sealed]
//!                           [--subsets N] [--block BYTES] [--second N] [--failures FILE]
//! ```
//!
//! `dry` runs the workload in a plain directory and the check once on what
//! it left: no power cut. With `--stop-after N` the workload stops after
//! its first `N` marks, as if the site were stopped there, so the check
//! sees each state between two steps.
//!
//! `kernel` runs the workload on a real file system over `dm-log-writes`
//! and the check on states a power cut could have left the device in:
//! after each logged entry, with up to `--subsets` subsets (default 32) of
//! the writes still in the device's cache, and with each write torn at a
//! block boundary. That is a sample of the states at each entry, not all
//! of them. Up to
//! `--second` more states (default 2000) come from a second power cut
//! during the writes the check itself does. It needs Linux, root or
//! passwordless `sudo`, and the `dm-log-writes` module.
//!
//! The workload, one step after another on one account: an administrator
//! adds it; it gets a session, an API key, a remembered device and a reset
//! link, and its password is reset the way `wasp password` does it; it gets
//! a new set of each, and changes its password while signed in; two-step
//! sign-in goes on, then off; a second account signs up held for
//! confirmation; the first signs in three more times, then signs out,
//! signs out everywhere and is disabled; and an administrator removes it. `--sealed` keys the database from a master secret made
//! for the run, as a site with one does.
//!
//! With `--failures FILE`, the report of a crash state that fails goes to
//! that file and only the fact is printed. The CI jobs encrypt the file.
//!
//! What is wasp's: `NexAuth` and its nex-db store, called as the site and
//! the `wasp` tool call them. What is outage's: the device, the marks, the
//! states and the report. The folder's README says what is covered and
//! what is not.

use std::{
    collections::BTreeMap,
    env,
    net::{IpAddr, Ipv4Addr},
    path::{Path, PathBuf},
    process::ExitCode,
    sync::{
        Mutex,
        atomic::{AtomicU8, AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime},
};

use outage::{
    Acks, Budget, Outage,
    kernel::{FileSystem, Kernel},
};
use wasp::nex::{Added, CodeCheck, NexAuth, NexDb, PasswordStep, Registered, Scopes, SignInFrom};
use wasp_core::UserId;

const USAGE: &str = "usage: wasp-accounts-case dry [--sealed] [--short] [--stop-after N] [--twice] [--sessions] [--plant entry|session|key|revive] [DIR]
       wasp-accounts-case kernel --fs ext4|xfs --work DIR --mount DIR [--sealed] [--short] \
[--subsets N] [--block BYTES] [--second N] [--failures FILE]";

fn main() -> ExitCode {
    let args: Vec<String> = env::args().skip(1).collect();
    let outcome = match args.first().map(String::as_str) {
        Some("dry") => dry(&args[1..]),
        Some("kernel") => Options::parse(&args[1..]).and_then(|o| kernel(&o)),
        _ => Err(USAGE.to_owned()),
    };
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            eprintln!("{message}");
            ExitCode::FAILURE
        }
    }
}

/// The workload and the check once, with no power cut.
fn dry(args: &[String]) -> Result<(), String> {
    let (mut sealed, mut dir, mut stop, mut twice) = (false, None, usize::MAX, false);
    let mut planted: Option<String> = None;
    let mut args = args.iter();
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--sealed" => sealed = true,
            "--short" => FOCUS.store(REMOVAL_ONLY, Ordering::Relaxed),
            "--sessions" => FOCUS.store(SESSIONS_ONLY, Ordering::Relaxed),
            "--twice" => twice = true,
            "--plant" => planted = Some(args.next().ok_or("--plant needs a value")?.clone()),
            "--stop-after" => {
                stop = args
                    .next()
                    .ok_or("--stop-after needs a value")?
                    .parse()
                    .map_err(text)?;
            }
            other => dir = Some(other),
        }
    }
    STOP_AFTER.store(stop, Ordering::Relaxed);
    let (dir, ours) = match dir {
        Some(dir) => (PathBuf::from(dir), false),
        None => (
            env::temp_dir().join(format!("outage-wasp-accounts-{}", std::process::id())),
            true,
        ),
    };
    let result = outage::dry_run(
        &dir,
        |dir: &Path, acks: &mut Acks<Ack>| workload(dir, acks, sealed),
        |dir: &Path, acked: &[Ack]| {
            // A planted fault: a piece of the removed account written back,
            // before the check when the removal returned, else between the
            // two checks (after the check's own removal).
            let landed = acked.iter().any(|a| matches!(a, Ack::Removed(_)));
            if let Some(what) = &planted
                && landed
            {
                plant(dir, acked, sealed, what)?;
            }
            check(dir, acked, sealed)?;
            // Once more on what the check's own writes left, as a second
            // power cut just after them would leave it.
            if twice {
                if let Some(what) = &planted
                    && !landed
                {
                    plant(dir, acked, sealed, what)?;
                }
                check(dir, acked, sealed)?;
            }
            Ok::<(), String>(())
        },
    );
    if ours {
        let _ = std::fs::remove_dir_all(&dir);
    }
    let pushed = result.map_err(text)?;
    println!(
        "no power cut ({}): the workload pushed {pushed} acknowledgements and attempts, \
         and the check accepts what it left",
        if sealed { "sealed" } else { "plain" }
    );
    Ok(())
}

/// What `kernel` was asked for.
struct Options {
    fs: FileSystem,
    work: PathBuf,
    mount: PathBuf,
    sealed: bool,
    subsets: usize,
    block: u64,
    second: usize,
    failures: Option<String>,
}

impl Options {
    fn parse(args: &[String]) -> Result<Self, String> {
        let (mut fs, mut work, mut mount, mut failures) = (None, None, None, None);
        let (mut subsets, mut block, mut second, mut sealed) = (32usize, 4096u64, 2000usize, false);
        let mut args = args.iter();
        while let Some(arg) = args.next() {
            let mut value = || args.next().ok_or(format!("{arg} needs a value"));
            match arg.as_str() {
                "--fs" => fs = Some(value()?.clone()),
                "--work" => work = Some(value()?.clone()),
                "--mount" => mount = Some(value()?.clone()),
                "--sealed" => sealed = true,
                "--short" => FOCUS.store(REMOVAL_ONLY, Ordering::Relaxed),
                "--sessions" => FOCUS.store(SESSIONS_ONLY, Ordering::Relaxed),
                "--subsets" => subsets = value()?.parse().map_err(text)?,
                "--block" => block = value()?.parse().map_err(text)?,
                "--second" => second = value()?.parse().map_err(text)?,
                "--failures" => failures = Some(value()?.clone()),
                other => return Err(format!("unknown argument {other}\n{USAGE}")),
            }
        }
        Ok(Self {
            fs: match fs.as_deref() {
                Some("ext4") => FileSystem::Ext4,
                Some("xfs") => FileSystem::Xfs,
                other => return Err(format!("--fs ext4|xfs, not {other:?}")),
            },
            work: work.ok_or("--work DIR is missing")?.into(),
            mount: mount.ok_or("--mount DIR is missing")?.into(),
            sealed,
            subsets,
            block,
            second,
            failures,
        })
    }

    /// A failing state's report goes to the `--failures` file when there is
    /// one, and only the fact is returned.
    fn failed(&self, what: &str, report: &str) -> String {
        match &self.failures {
            Some(path) => match append(path, &format!("{what}\n{report}\n")) {
                Ok(()) => format!("a crash state fails the check; its report is in {path}"),
                Err(e) => format!("a crash state fails the check; {path}: {e}"),
            },
            None => format!("{what}\n{report}"),
        }
    }
}

fn append(path: &str, text: &str) -> std::io::Result<()> {
    use std::io::Write as _;
    std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)?
        .write_all(text.as_bytes())
}

/// The workload on a logged device, the check on every crash state.
fn kernel(options: &Options) -> Result<(), String> {
    let kernel = Kernel::new(&options.work, &options.mount)
        .file_system(options.fs)
        .subsets(options.subsets)
        .block(options.block);
    let outage = Outage::new().kernel(kernel);
    let outage = match options.second {
        0 => outage.without_recovery_crashes(),
        states => outage.recovery(Budget::new(8, states)),
    };
    let sealed = options.sealed;
    let result = outage.run(
        |dir: &Path, acks: &mut Acks<Ack>| workload(dir, acks, sealed),
        |dir: &Path, acked: &[Ack]| check(dir, acked, sealed),
    );
    let report = match result {
        Ok(report) => report,
        Err(outage::Error::Failed(failure)) => {
            return Err(options.failed("power cut", &failure.to_string()));
        }
        Err(other) => return Err(text(other)),
    };
    println!("{} ({})", report, if sealed { "sealed" } else { "plain" });
    println!(
        "{} crash states checked, {} more after a second crash during recovery \
         ({} crash points in recovery), exhaustive at each crash point: {}, in recovery: {}",
        report.states_checked,
        report.recovery_states_checked,
        report.recovery_crash_points,
        report.exhaustive,
        report.recovery_exhaustive
    );
    println!("checks run, by where the crash fell:");
    for (phase, n) in PHASES.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        println!("  {n:>7}  {phase}");
    }
    println!(
        "first-crash states, told apart by what their files hold: {}",
        FIRSTS.lock().unwrap_or_else(|p| p.into_inner()).len()
    );
    println!(
        "by commit: first-crash states told apart, first-crash checks run (the same state \
         may be checked more than once), checks after a second crash in them:"
    );
    for (part, (firsts, tried, seconds)) in PARTS.lock().unwrap_or_else(|p| p.into_inner()).iter() {
        println!("  {:>7} {:>7} {:>7}  {part}", firsts.len(), tried, seconds);
    }
    Ok(())
}

// ----- the workload ------------------------------------------------------------

const EMAIL: &str = "one@example.com";
const NAME: &str = "One";
/// The password the account is added with, the one the reset sets, and
/// the one the change sets.
const PASSWORDS: [&str; 3] = [
    "the first long password 1",
    "the second long password 2",
    "the third long password 3",
];
const EMAIL_TWO: &str = "two@example.com";
const PASSWORD_TWO: &str = "the other account's password 4";

/// The marks the workload leaves on the device, in order. A `...Try` mark
/// comes just before the call, the next mark once it returned.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Ack {
    /// The master secret, when sealed, is on the device.
    Ready,
    AddTry,
    /// The administrator's add returned this account.
    Added(u128),
    /// A sign-in of set `n` (1 before the reset, 2 before the change),
    /// from address `10.0.0.n`.
    SessionTry(u8),
    Session(u8),
    /// An API key of set `n`, labelled `key-n`.
    KeyTry(u8),
    Key(u8),
    /// A device of set `n` remembered at this time (Unix milliseconds).
    /// The site keeps that in the device's cookie: nothing is stored.
    Device(u8, u64),
    /// A reset link of set `n` made at this time. The link carries it:
    /// nothing is stored.
    Link(u8, u64),
    ResetTry,
    /// `wasp password` returned: the second password is set.
    Reset,
    ChangeTry,
    /// The signed-in change returned: the third password is set, with a
    /// new session from `10.0.0.3`.
    Changed,
    TotpStartTry,
    /// Two-step sign-in started with this secret, still only pending.
    TotpStarted(String),
    ConfirmTry,
    /// Two-step is on; these recovery codes were shown.
    Confirmed(Vec<String>),
    OffTry,
    /// Two-step is off.
    Off,
    RegisterTry,
    /// The second account signed up, held.
    Registered(u128),
    /// A sign-in of `n` (4 to 6) returned, from `10.0.0.n`, with its token.
    SignedIn(u8, String),
    /// Session 4 signs out with its token.
    SignOutTry,
    SignedOut,
    /// Every session of the account ends (5 and the change's 3).
    EverywhereTry,
    Everywhere,
    /// The account is disabled (by itself, which wasp allows here): session
    /// 6 ends.
    DisableTry,
    Disabled,
    RemoveTry,
    /// The administrator's removal of the first account returned, with
    /// this many of its session records left for the cleanup.
    Removed(usize),
    /// The database is closed.
    Closed,
}

/// Writes back one record of the first account, as a removal that left it
/// would: its directory entry, a session record or a key record. For
/// `dry --plant`, to show the check finds what a removal leaves behind.
fn plant(dir: &Path, acked: &[Ack], sealed: bool, what: &str) -> Result<(), String> {
    let user = acked
        .iter()
        .find_map(|a| match a {
            Ack::Added(u) => Some(*u),
            _ => None,
        })
        .ok_or("--plant needs a state after the add")?;
    if what == "revive" {
        // A session from 10.0.0.5 again, as if the sign-out everywhere had
        // left it.
        let db = open_db(dir, sealed)?;
        let auth = NexAuth::new(db.clone());
        let opened = auth.open_session(UserId(user), &from(5)).map_err(store);
        drop(auth);
        close_db(db)?;
        return opened.map(|_| ());
    }
    let db = raw_db(dir, sealed)?;
    let hex = format!("{user:032x}");
    let record = match what {
        "entry" => nex_db::Entity::new("account")
            .path(format!("/{hex}"))
            .field("identifier", "planted@example.com"),
        "session" => nex_db::Entity::new("session")
            .path(format!("/{hex}/s/planted"))
            .field("address", "10.0.0.9"),
        "key" => nex_db::Entity::new("api_key")
            .path(format!("/{hex}/k/planted"))
            .field("label", "planted"),
        other => return Err(format!("--plant entry|session|key|revive, not {other}")),
    };
    db.content()
        .put(record.site("wasp-accounts"))
        .map_err(text)?;
    drop(db);
    Ok(())
}

/// The database opened with nex-db itself, keyed as wasp keys it.
fn raw_db(dir: &Path, sealed: bool) -> Result<nex_db::Database, String> {
    let keys = if sealed {
        let master = wasp::secret::read(&dir.join("gate.key"))?;
        let mut key = *wasp::secret::derive(&master, wasp::secret::DATABASE_KEY)?;
        nex_db::Keys::secret(&mut key)
    } else {
        nex_db::Keys::in_directory()
    };
    nex_db::Database::builder(dir.join("nex"))
        .keys(keys)
        .open()
        .map_err(text)
}

/// wasp's session records on the disk, by account (32 hex digits): the
/// ids of the sessions they name.
fn session_records(dir: &Path, sealed: bool) -> Result<BTreeMap<String, Vec<String>>, String> {
    let db = raw_db(dir, sealed)?;
    let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
    {
        let content = db.content();
        let mut page = content
            .list(
                &nex_db::Listing::latest("session")
                    .site("wasp-accounts")
                    .limit(1000),
            )
            .map_err(text)?;
        loop {
            for e in page.items() {
                if let Some((hex, id)) = e
                    .route()
                    .and_then(|(_, p)| p.strip_prefix('/'))
                    .and_then(|p| p.split_once("/s/"))
                {
                    out.entry(hex.to_owned()).or_default().push(id.to_owned());
                }
            }
            match page.next() {
                Some(c) => page = content.next_page(c).map_err(text)?,
                None => break,
            }
        }
    }
    drop(db);
    Ok(out)
}

/// The session records the check found before wasp opened the database
/// (so before its sweep), and the account's live sessions when the check
/// is done with it.
static BEFORE: Mutex<BTreeMap<String, Vec<String>>> = Mutex::new(BTreeMap::new());
static LIVE_AFTER: Mutex<Option<Vec<String>>> = Mutex::new(None);
/// Whether this check runs on a state a second crash left: the first
/// check may have enabled a disabled account.
static SECOND: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Whether the check found the account disabled (it enables it before the
/// passwords are tried: a disabled account takes none).
static SUSPENDED: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);
/// Whether the state held the account disabled, for the counts.
static DISABLED_SEEN: std::sync::atomic::AtomicBool = std::sync::atomic::AtomicBool::new(false);

fn open_db(dir: &Path, sealed: bool) -> Result<NexDb, String> {
    let key = if sealed {
        let master = wasp::secret::read(&dir.join("gate.key"))?;
        Some(wasp::secret::derive(&master, wasp::secret::DATABASE_KEY)?)
    } else {
        None
    };
    NexDb::open_keyed(&dir.join("nex"), Duration::ZERO, key.as_deref())
        .map_err(|e| format!("the database does not open: {e}"))
}

fn close_db(db: NexDb) -> Result<(), String> {
    db.close(Duration::from_secs(30))
        .map_err(|held| format!("the database did not close: {held} handle(s) held"))
}

/// A new master secret in `path`, on the device before the workload
/// begins.
fn new_secret(path: &Path) -> Result<(), String> {
    let _ = wasp::secret::read_or_create(path)?;
    std::fs::OpenOptions::new()
        .write(true)
        .open(path)
        .and_then(|f| f.sync_all())
        .map_err(text)?;
    #[cfg(unix)]
    if let Some(parent) = path.parent()
        && let Ok(d) = std::fs::File::open(parent)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| u64::try_from(d.as_millis()).unwrap_or(u64::MAX))
}

/// A few milliseconds, so the times on either side differ.
fn pause() {
    std::thread::sleep(Duration::from_millis(5));
}

/// Where sign-in `n` comes from.
fn from(n: u8) -> SignInFrom {
    SignInFrom::new(None, Some(IpAddr::V4(Ipv4Addr::new(10, 0, 0, n))))
}

fn address(n: u8) -> String {
    format!("10.0.0.{n}")
}

fn label(n: u8) -> String {
    format!("key-{n}")
}

/// The code an authenticator app shows at `secs` (Unix seconds) for the
/// base32 `secret`: RFC 6238, SHA-1, 30 seconds, 6 digits.
fn totp_at(secret: &str, secs: u64) -> String {
    use hmac::Mac as _;
    let mut bits = 0u64;
    let mut n = 0;
    let mut key = Vec::new();
    for c in secret.bytes() {
        let v = match c {
            b'A'..=b'Z' => c - b'A',
            b'a'..=b'z' => c - b'a',
            b'2'..=b'7' => c - b'2' + 26,
            _ => continue,
        };
        bits = (bits << 5) | u64::from(v);
        n += 5;
        if n >= 8 {
            n -= 8;
            key.push(u8::try_from((bits >> n) & 0xff).unwrap_or(0));
        }
    }
    let mut mac = hmac::Hmac::<sha1::Sha1>::new_from_slice(&key).expect("any key length");
    mac.update(&(secs / 30).to_be_bytes());
    let digest = mac.finalize().into_bytes();
    let at = usize::from(digest[19] & 0x0f);
    let value = u32::from_be_bytes([digest[at], digest[at + 1], digest[at + 2], digest[at + 3]])
        & 0x7fff_ffff;
    format!("{:06}", value % 1_000_000)
}

fn totp_now(secret: &str) -> String {
    totp_at(secret, now_ms() / 1000)
}

/// Waits for the next 30-second step of the app's codes to begin, plus a
/// second.
fn next_step() {
    let ms = now_ms();
    std::thread::sleep(Duration::from_millis(30_000 - ms % 30_000 + 1000));
}

/// Marks the workload pushes before it stops (`dry --stop-after`).
static STOP_AFTER: AtomicUsize = AtomicUsize::new(usize::MAX);

/// The whole workload, or a short one. `--short`: the account is added,
/// signs in once and makes one key, and is removed; most crash points then
/// fall in the removal. `--sessions`: two-step and the held sign-up are
/// left out, so most fall in the commits that end sessions.
static FOCUS: AtomicU8 = AtomicU8::new(WHOLE);
const WHOLE: u8 = 0;
const REMOVAL_ONLY: u8 = 1;
const SESSIONS_ONLY: u8 = 2;

/// The workload stopped early on purpose.
const STOPPED: &str = "stopped after the marks asked for";

/// Marks pushed so far in this run of the workload.
static PUSHED: AtomicUsize = AtomicUsize::new(0);

/// Pushes `ack`, unless the workload is to stop first.
fn mark(acks: &mut Acks<Ack>, ack: Ack) -> Result<(), String> {
    if PUSHED.fetch_add(1, Ordering::Relaxed) >= STOP_AFTER.load(Ordering::Relaxed) {
        return Err(STOPPED.to_owned());
    }
    acks.push(ack);
    Ok(())
}

fn workload(dir: &Path, acks: &mut Acks<Ack>, sealed: bool) -> Result<(), String> {
    PUSHED.store(0, Ordering::Relaxed);
    if sealed {
        new_secret(&dir.join("gate.key"))?;
    }
    mark(acks, Ack::Ready)?;
    let db = open_db(dir, sealed)?;
    let auth = NexAuth::new(db.clone());
    let outcome = steps(&auth, acks);
    drop(auth);
    close_db(db)?;
    match outcome.and_then(|()| mark(acks, Ack::Closed)) {
        Err(e) if e == STOPPED => Ok(()),
        other => other,
    }
}

fn steps(auth: &NexAuth, acks: &mut Acks<Ack>) -> Result<(), String> {
    let store = |e: wasp::content::StoreError| format!("{e:?}");
    mark(acks, Ack::AddTry)?;
    let user = match auth
        .add_account(EMAIL, NAME, "member", Some(PASSWORDS[0]))
        .map_err(store)?
    {
        Added::Made(user) => user,
        other => return Err(format!("the add was refused: {other:?}")),
    };
    mark(acks, Ack::Added(user.0))?;
    for n in [1u8, 2] {
        mark(acks, Ack::SessionTry(n))?;
        auth.open_session(user, &from(n)).map_err(store)?;
        mark(acks, Ack::Session(n))?;
        mark(acks, Ack::KeyTry(n))?;
        let scopes = Scopes::parse(["account:read"])?;
        auth.create_api_key(user, &label(n), scopes, 30)
            .map_err(store)??;
        mark(acks, Ack::Key(n))?;
        if FOCUS.load(Ordering::Relaxed) == REMOVAL_ONLY {
            return remove(auth, acks, user);
        }
        pause();
        mark(acks, Ack::Device(n, now_ms()))?;
        pause();
        mark(acks, Ack::Link(n, now_ms()))?;
        pause();
        if n == 1 {
            mark(acks, Ack::ResetTry)?;
            auth.reset_password(EMAIL, PASSWORDS[1]).map_err(store)??;
            mark(acks, Ack::Reset)?;
        } else {
            mark(acks, Ack::ChangeTry)?;
            auth.change_password(user, PASSWORDS[1], PASSWORDS[2], &from(3), None)
                .map_err(store)?
                .map_err(|e| format!("the change was refused: {e:?}"))?;
            mark(acks, Ack::Changed)?;
        }
    }
    if FOCUS.load(Ordering::Relaxed) == SESSIONS_ONLY {
        endings(auth, acks, user)?;
        return remove(auth, acks, user);
    }
    mark(acks, Ack::TotpStartTry)?;
    let (secret, _) = auth.start_totp(user, "outage").map_err(store)?;
    let secret = secret.to_string();
    mark(acks, Ack::TotpStarted(secret.clone()))?;
    // Clear of a step's edge, so the code is the one the app shows.
    if now_ms() % 30_000 > 27_000 {
        next_step();
    }
    mark(acks, Ack::ConfirmTry)?;
    let codes = auth
        .confirm_totp(user, &totp_now(&secret))
        .map_err(store)?
        .ok_or("the app's code was refused")?;
    mark(acks, Ack::Confirmed(codes))?;
    // The check signs in with a code of a later step than this one.
    next_step();
    mark(acks, Ack::OffTry)?;
    auth.remove_totp(user).map_err(store)?;
    mark(acks, Ack::Off)?;
    mark(acks, Ack::RegisterTry)?;
    let two = match auth
        .register_held(EMAIL_TWO, "Two", PASSWORD_TWO)
        .map_err(store)?
    {
        Registered::Made(user) => user,
        other => return Err(format!("the sign-up was refused: {other:?}")),
    };
    mark(acks, Ack::Registered(two.0))?;
    endings(auth, acks, user)?;
    remove(auth, acks, user)
}

/// Three more sign-ins, from `10.0.0.4` to `10.0.0.6`, each followed by a
/// commit that ends sessions: a sign-out with the token, a sign-out
/// everywhere, and a disable.
fn endings(auth: &NexAuth, acks: &mut Acks<Ack>, user: UserId) -> Result<(), String> {
    for n in 4u8..=6 {
        mark(acks, Ack::SessionTry(n))?;
        let cookie = auth.open_session(user, &from(n)).map_err(store)?;
        let token = cookie
            .split(';')
            .next()
            .and_then(|c| c.split_once('='))
            .map(|(_, t)| t.to_owned())
            .ok_or("the session cookie holds no token")?;
        mark(acks, Ack::SignedIn(n, token.clone()))?;
        if n >= 5 {
            // A device remembered now, which the commit after must forget.
            pause();
            mark(acks, Ack::Device(n, now_ms()))?;
            pause();
        }
        match n {
            4 => {
                mark(acks, Ack::SignOutTry)?;
                auth.sign_out(&token).map_err(store)?;
                mark(acks, Ack::SignedOut)?;
            }
            5 => {
                mark(acks, Ack::EverywhereTry)?;
                auth.sign_out_everywhere(user).map_err(store)?;
                mark(acks, Ack::Everywhere)?;
            }
            _ => {
                mark(acks, Ack::DisableTry)?;
                auth.disable(user, user).map_err(store)?;
                mark(acks, Ack::Disabled)?;
            }
        }
    }
    Ok(())
}

/// The administrator removes the first account.
fn remove(auth: &NexAuth, acks: &mut Acks<Ack>, user: UserId) -> Result<(), String> {
    mark(acks, Ack::RemoveTry)?;
    let removed = auth
        .remove(user)
        .map_err(|e| format!("the removal: {e:?}"))?;
    mark(acks, Ack::Removed(removed.left))?;
    Ok(())
}

// ----- the check ---------------------------------------------------------------

static PHASES: Mutex<BTreeMap<String, usize>> = Mutex::new(BTreeMap::new());

fn count(phase: String) {
    *PHASES
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .entry(phase)
        .or_default() += 1;
}

/// Where the crash fell, by the last mark before it.
fn phase(acked: &[Ack]) -> String {
    match acked.last() {
        None => "before the secret".to_owned(),
        Some(Ack::Ready) => "before the add".to_owned(),
        Some(Ack::AddTry) => "during the add".to_owned(),
        Some(Ack::Added(_)) => "after the add".to_owned(),
        Some(Ack::SessionTry(n)) => format!("during sign-in {n}"),
        Some(Ack::Session(n)) => format!("after sign-in {n}"),
        Some(Ack::KeyTry(n)) => format!("during key {n}"),
        Some(Ack::Device(n, _)) if *n >= 5 => format!("after device {n}"),
        Some(Ack::Key(n) | Ack::Device(n, _) | Ack::Link(n, _)) => format!("after key {n}"),
        Some(Ack::ResetTry) => "during the password reset".to_owned(),
        Some(Ack::Reset) => "after the password reset".to_owned(),
        Some(Ack::ChangeTry) => "during the password change".to_owned(),
        Some(Ack::Changed) => "after the password change".to_owned(),
        Some(Ack::TotpStartTry) => "during the two-step start".to_owned(),
        Some(Ack::TotpStarted(_)) => "after the two-step start".to_owned(),
        Some(Ack::ConfirmTry) => "during two-step on".to_owned(),
        Some(Ack::Confirmed(_)) => "after two-step on".to_owned(),
        Some(Ack::OffTry) => "during two-step off".to_owned(),
        Some(Ack::Off) => "after two-step off".to_owned(),
        Some(Ack::RegisterTry) => "during the held sign-up".to_owned(),
        Some(Ack::Registered(_)) => "after the held sign-up".to_owned(),
        Some(Ack::SignedIn(n, _)) => format!("after sign-in {n}"),
        Some(Ack::SignOutTry) => "during the sign-out".to_owned(),
        Some(Ack::SignedOut) => "after the sign-out".to_owned(),
        Some(Ack::EverywhereTry) => "during the sign-out everywhere".to_owned(),
        Some(Ack::Everywhere) => "after the sign-out everywhere".to_owned(),
        Some(Ack::DisableTry) => "during the disable".to_owned(),
        Some(Ack::Disabled) => "after the disable".to_owned(),
        Some(Ack::RemoveTry) => "during the removal".to_owned(),
        Some(Ack::Removed(_)) => "after the removal".to_owned(),
        Some(Ack::Closed) => "after the close".to_owned(),
    }
}

fn check(dir: &Path, acked: &[Ack], sealed: bool) -> Result<(), String> {
    // The check's first write: a state that holds this file is one a second
    // crash left, cut during an earlier check of the same first state.
    let marker = dir.join("outage-check-ran");
    let second = marker.exists();
    SECOND.store(second, Ordering::Relaxed);
    // A first crash's state, by what its files hold: outage may check one
    // state more than once (to record its recovery), and a second crash cut
    // before the marker reached the disk leaves a first crash's files.
    let print = if second {
        None
    } else {
        Some(fingerprint(&dir.join("nex"))?)
    };
    mark_file(dir, &marker)?;
    let user = acked.iter().find_map(|a| match a {
        Ack::Added(u) => Some(*u),
        _ => None,
    });
    if user.is_some() {
        *BEFORE.lock().unwrap_or_else(|p| p.into_inner()) = session_records(dir, sealed)?;
    }
    *LIVE_AFTER.lock().unwrap_or_else(|p| p.into_inner()) = None;
    DISABLED_SEEN.store(false, Ordering::Relaxed);
    let db = open_db(dir, sealed)?;
    let auth = NexAuth::new(db.clone());
    let outcome = holds(&auth, acked);
    drop(auth);
    close_db(db)?;
    let what = outcome?;
    // Past the sweep the check's first look at the sessions ran: no record
    // of a session that ended.
    let live = LIVE_AFTER.lock().unwrap_or_else(|p| p.into_inner()).clone();
    if let (Some(user), Some(live)) = (user, live) {
        let after = session_records(dir, sealed)?;
        let hex = format!("{user:032x}");
        if let Some(stale) = after
            .get(&hex)
            .and_then(|ids| ids.iter().find(|id| !live.contains(id)))
        {
            return Err(format!(
                "past the sweep, a session record outlives its session ({stale})"
            ));
        }
    }
    count(format!("{}: {what}", phase(acked)));
    let part = commit_part(acked, &what);
    let mut parts = PARTS.lock().unwrap_or_else(|p| p.into_inner());
    match print {
        Some(print) => {
            FIRSTS
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .insert(print);
            if let Some(part) = part {
                let entry = parts.entry(part).or_default();
                entry.0.insert(print);
                entry.2 += 1;
            }
        }
        None => {
            if let Some(part) = part {
                parts.entry(part).or_default().1 += 1;
            }
        }
    }
    Ok(())
}

/// What the files under `dir` hold, as one number.
fn fingerprint(dir: &Path) -> Result<u64, String> {
    use std::hash::{Hash, Hasher};
    let mut files = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else {
            continue;
        };
        for e in entries.flatten() {
            let path = e.path();
            if path.is_dir() {
                todo.push(path);
            } else {
                files.push(path);
            }
        }
    }
    files.sort();
    let mut h = std::collections::hash_map::DefaultHasher::new();
    for f in files {
        f.strip_prefix(dir).unwrap_or(&f).hash(&mut h);
        std::fs::read(&f).unwrap_or_default().hash(&mut h);
    }
    Ok(h.finish())
}

/// First-crash states seen, by fingerprint.
static FIRSTS: Mutex<std::collections::BTreeSet<u64>> =
    Mutex::new(std::collections::BTreeSet::new());
/// For each part of a commit that ends sessions or removes the account:
/// the first-crash states in it, and the checks after a second crash
/// whose first crash fell in it.
#[allow(clippy::type_complexity)]
static PARTS: Mutex<BTreeMap<String, (std::collections::BTreeSet<u64>, usize, usize)>> =
    Mutex::new(BTreeMap::new());

/// Which commit the last mark leaves under way or just returned, and how
/// far it got.
fn commit_part(acked: &[Ack], what: &str) -> Option<String> {
    let at = |n: usize, s: &str| Some(format!("{n:02}. {s}"));
    match acked.last()? {
        Ack::ResetTry => at(1, "reset under way"),
        Ack::Reset => at(2, "reset returned"),
        Ack::ChangeTry => at(3, "password change under way"),
        Ack::Changed => at(4, "password change returned"),
        Ack::SignOutTry => at(5, "sign-out under way"),
        Ack::SignedOut => at(6, "sign-out returned"),
        Ack::EverywhereTry => at(7, "sign-out everywhere under way"),
        Ack::Everywhere => at(8, "sign-out everywhere returned"),
        Ack::DisableTry if DISABLED_SEEN.load(Ordering::Relaxed) => {
            at(10, "disable: the suspension landed, disable() not returned")
        }
        Ack::DisableTry => at(9, "disable: the suspension not on the disk"),
        Ack::Disabled => at(11, "disable returned"),
        Ack::RemoveTry if what.starts_with("removed") => {
            at(13, "removal: its commit landed, remove() not returned")
        }
        Ack::RemoveTry => at(12, "removal: its commit not on the disk"),
        Ack::Removed(_) => at(14, "removal returned"),
        Ack::Closed if pushed(acked, &Ack::RemoveTry) => at(15, "after the close"),
        _ => None,
    }
}

/// The check's marker, written and flushed with its folder.
fn mark_file(dir: &Path, marker: &Path) -> Result<(), String> {
    let file = std::fs::File::create(marker).map_err(text)?;
    file.sync_all().map_err(text)?;
    // A folder is flushed on Linux, where the power cuts run; Windows
    // refuses to open one for it.
    #[cfg(unix)]
    std::fs::File::open(dir)
        .and_then(|d| d.sync_all())
        .map_err(text)?;
    #[cfg(not(unix))]
    let _ = dir;
    Ok(())
}

fn store(e: wasp::content::StoreError) -> String {
    format!("{e:?}")
}

/// Whether the workload pushed this mark.
fn pushed(acked: &[Ack], want: &Ack) -> bool {
    acked.contains(want)
}

/// The account as an administrator's add left it, then its passwords and
/// secrets, then two-step, then the held sign-up. What the state was, in
/// words, or what is wrong with it.
fn holds(auth: &NexAuth, acked: &[Ack]) -> Result<String, String> {
    // A listing leaves out an account it can't read: every account the
    // directory names must read whole.
    auth.accounts().map_err(store)?;
    let damaged = auth.damaged_accounts();
    if !damaged.is_empty() {
        return Err(format!("account(s) that can't be read: {damaged:?}"));
    }
    let added = acked.iter().find_map(|a| match a {
        Ack::Added(u) => Some(UserId(*u)),
        _ => None,
    });
    let known = auth.known(EMAIL).map_err(store)?;
    let user = match (added, known) {
        (None, None) => {
            if pushed(acked, &Ack::AddTry) {
                free_again(auth)?;
            }
            return Ok("no account".to_owned());
        }
        (None, Some(user)) => return half_added(auth, user),
        (Some(user), None) if pushed(acked, &Ack::RemoveTry) => {
            return removed(auth, acked, user).map(|s| format!("removed, {s}"));
        }
        (Some(_), None) => return Err("the add returned and the account is not listed".into()),
        // The check's own add of the email again, after a removal, cut off
        // by a second crash: the first account gone as a whole, and the new
        // one as an add that had not returned leaves it.
        (Some(a), Some(other)) if a != other && pushed(acked, &Ack::RemoveTry) => {
            let signed_up = gone(auth, acked, a)?;
            let then = half_added(auth, other)?;
            return Ok(format!(
                "removed, {signed_up}, added again by the check: {then}"
            ));
        }
        (Some(a), Some(user)) if a != user => {
            return Err(format!(
                "the email names account {:x}, not the one added",
                user.0
            ));
        }
        (Some(_), Some(user)) => user,
    };
    if !auth
        .role_names(user)
        .map_err(store)?
        .iter()
        .any(|r| r == "member")
    {
        return Err("the add returned and the account holds no member role".into());
    }
    if acked.iter().any(|a| matches!(a, Ack::Removed(_))) {
        return Err("the removal returned and the account is still listed".into());
    }
    let suspended = !auth.may_sign_in(user).map_err(store)?;
    if suspended && !pushed(acked, &Ack::DisableTry) {
        return Err("the account may not sign in, and no disable was tried".into());
    }
    if pushed(acked, &Ack::Disabled) && !suspended && !SECOND.load(Ordering::Relaxed) {
        return Err("the disable returned and the account may sign in".into());
    }
    SUSPENDED.store(suspended, Ordering::Relaxed);
    DISABLED_SEEN.store(suspended, Ordering::Relaxed);
    if suspended {
        // Checked as disabled in `secrets`; enabled first, since a disabled
        // account takes no password.
        if !auth.enable(user, user).map_err(store)? {
            return Err("the disabled account does not take an enable".into());
        }
    }
    let generation = secrets(auth, acked, user)?;
    let two_step = two_step(auth, acked, user, PASSWORDS[generation - 1])?;
    let signed_up = held_sign_up(auth, acked)?;
    auth.set_chat_mail(user, false).map_err(store)?;
    if pushed(acked, &Ack::RemoveTry) {
        // The removal had not landed: the account is whole, and removing it
        // again takes all of it.
        let again = auth.remove(user).map_err(store)?;
        if again.left != 0 {
            return Err(format!(
                "removing it again left {} session records",
                again.left
            ));
        }
        let gone = removed(auth, acked, user)?;
        return Ok(format!(
            "password {generation}, two-step {two_step}, {signed_up}; not removed, then {gone}"
        ));
    }
    Ok(format!(
        "password {generation}, two-step {two_step}, {signed_up}"
    ))
}

/// The first account is gone as a whole: not there, not listed, nothing
/// of what wasp kept beside it left for the cleanup, the second account
/// as it was, and the email free to add again.
fn removed(auth: &NexAuth, acked: &[Ack], user: UserId) -> Result<String, String> {
    let signed_up = gone(auth, acked, user)?;
    free_again(auth)?;
    Ok(format!("nothing left, {signed_up}"))
}

/// The first account is gone as a whole, as [`removed`] says, whatever
/// holds its email now; what the held sign-up was, in words.
fn gone(auth: &NexAuth, acked: &[Ack], user: UserId) -> Result<String, String> {
    *LIVE_AFTER.lock().unwrap_or_else(|p| p.into_inner()) = Some(Vec::new());
    if let Some(left) = acked.iter().find_map(|a| match a {
        Ack::Removed(n) => Some(*n),
        _ => None,
    }) {
        if left != 0 {
            return Err(format!(
                "the removal returned with {left} session records left"
            ));
        }
    }
    if auth.exists(user).map_err(store)? {
        return Err("the account is removed and still exists".into());
    }
    if auth
        .account_rows()
        .map_err(store)?
        .iter()
        .any(|r| r.user == user)
    {
        return Err("the account is removed and the account list shows it".into());
    }
    let left = auth.cleanup(false, false).map_err(store)?;
    if left.found() != 0 {
        return Err(format!("the removal left records behind: {}", left.words()));
    }
    held_sign_up(auth, acked)
}

/// No account is listed: the email must be free to add again.
fn free_again(auth: &NexAuth) -> Result<(), String> {
    match auth
        .add_account(EMAIL, NAME, "member", Some(PASSWORDS[0]))
        .map_err(store)?
    {
        Added::Made(_) => Ok(()),
        Added::Taken => Err("the email is taken while the account list does not show it".into()),
        other => Err(format!("adding the account again: {other:?}")),
    }
}

/// The add had not returned and the account is listed: whole but for its
/// roles, which come last, and removable; then the email is free again.
fn half_added(auth: &NexAuth, user: UserId) -> Result<String, String> {
    let rows = auth.account_rows().map_err(store)?;
    if !rows.iter().any(|r| r.user == user) {
        return Err("the email is known and the account list does not show it".into());
    }
    let roles = auth.role_names(user).map_err(store)?;
    if !(roles.is_empty() || roles == ["member"]) {
        return Err(format!("a half-added account holds {roles:?}"));
    }
    if !auth.password_is(user, PASSWORDS[0]).map_err(store)? {
        return Err("a half-added account does not take its password".into());
    }
    auth.remove(user).map_err(store)?;
    if auth.known(EMAIL).map_err(store)?.is_some() {
        return Err("the removed account is still known".into());
    }
    free_again(auth)?;
    Ok(format!(
        "added, {}",
        if roles.is_empty() {
            "no role yet"
        } else {
            "member"
        }
    ))
}

/// Which of the three passwords works, and that every session, key,
/// remembered device and reset link matches it: those of the set made
/// for that password work, those of the sets before it don't. The number
/// of the password that works.
fn secrets(auth: &NexAuth, acked: &[Ack], user: UserId) -> Result<usize, String> {
    let mut works = Vec::new();
    for (i, password) in PASSWORDS.iter().enumerate() {
        if auth.password_is(user, password).map_err(store)? {
            works.push(i + 1);
        }
    }
    let generation = match works[..] {
        [g] => g,
        [] => return Err("none of the account's passwords works".into()),
        _ => return Err(format!("passwords {works:?} all work")),
    };
    let allowed = match generation {
        1 => !pushed(acked, &Ack::Reset),
        2 => pushed(acked, &Ack::ResetTry) && !pushed(acked, &Ack::Changed),
        _ => pushed(acked, &Ack::ChangeTry),
    };
    if !allowed {
        return Err(format!(
            "password {generation} works, which the steps that returned rule out"
        ));
    }
    // The first look at the sessions, which also runs a step of wasp's
    // sweep of records whose sessions ended.
    let rows = auth.sessions_of(user, None).map_err(store)?;
    let live_ids: Vec<String> = rows.iter().map(|s| s.id.clone()).collect();
    let sessions: Vec<String> = rows.into_iter().map(|s| s.address).collect();
    let suspended = SUSPENDED.load(Ordering::Relaxed);
    // Before the sweep, a record of a session that ended only while a
    // disable's records commit had not landed: every other commit that
    // ends sessions deletes their records in it.
    let disabling = pushed(acked, &Ack::DisableTry) && !pushed(acked, &Ack::Disabled);
    let before = BEFORE
        .lock()
        .unwrap_or_else(|p| p.into_inner())
        .get(&format!("{:032x}", user.0))
        .cloned()
        .unwrap_or_default();
    if let Some(stale) = before.iter().find(|id| !live_ids.contains(id))
        && !disabling
    {
        return Err(format!(
            "a session record outlived its session before any sweep ({stale})"
        ));
    }
    *LIVE_AFTER.lock().unwrap_or_else(|p| p.into_inner()) = Some(live_ids);
    // Whether a landed commit ended session `n`: `Some(true)` it did,
    // `None` one that would was under way, `Some(false)` none did.
    // A disable that landed ended every session, and an enable after it
    // (the first check's, before a second crash) brings none back.
    let disabled = suspended || pushed(acked, &Ack::Disabled);
    let maybe_disabled =
        !disabled && pushed(acked, &Ack::DisableTry) && SECOND.load(Ordering::Relaxed);
    let ended = |n: u8| -> Option<bool> {
        if disabled {
            return Some(true);
        }
        if maybe_disabled {
            return None;
        }
        let before_everywhere = n <= 5;
        if (before_everywhere && pushed(acked, &Ack::Everywhere))
            || (n == 4 && pushed(acked, &Ack::SignedOut))
        {
            return Some(true);
        }
        if (before_everywhere && pushed(acked, &Ack::EverywhereTry))
            || (n == 4 && pushed(acked, &Ack::SignOutTry))
        {
            return None;
        }
        Some(false)
    };
    let keys: Vec<String> = auth
        .api_keys(user)
        .map_err(store)?
        .into_iter()
        .map(|k| k.label)
        .collect();
    let changed = auth.secrets_changed_ms(user).map_err(store)?;
    let may = auth.may_sign_in(user).map_err(store)?;
    let rules = auth.rules(user).map_err(store)?;
    // `Some(true)`: must be there; `Some(false)`: must not; `None`: either.
    let want = |tried: bool, done: bool, live: bool| match (live, tried, done) {
        (false, _, _) | (true, false, _) => Some(false),
        (true, _, true) => Some(true),
        (true, true, false) => None,
    };
    let mut seen_sessions = 0;
    let mut seen_keys = 0;
    for n in [1u8, 2] {
        let live = usize::from(n) == generation;
        let what = |item: &str, there: bool, wanted: bool| {
            format!(
                "password {generation} works and {item} {n} {}",
                match (there, wanted) {
                    (true, false) => "still works",
                    _ => "does not",
                }
            )
        };
        let session = sessions.contains(&address(n));
        seen_sessions += usize::from(session);
        let wanted = match ended(n) {
            Some(true) => Some(false),
            None => None,
            Some(false) => want(
                pushed(acked, &Ack::SessionTry(n)),
                pushed(acked, &Ack::Session(n)),
                live,
            ),
        };
        if let Some(w) = wanted
            && w != session
        {
            return Err(what("session", session, w));
        }
        // A key stopped between nex-db and its label is listed unlabelled.
        let half = pushed(acked, &Ack::KeyTry(n)) && !pushed(acked, &Ack::Key(n));
        let key = keys.contains(&label(n)) || (half && keys.iter().any(String::is_empty));
        seen_keys += keys
            .iter()
            .filter(|k| **k == label(n) || (half && k.is_empty()))
            .count();
        if let Some(w) = want(
            pushed(acked, &Ack::KeyTry(n)),
            pushed(acked, &Ack::Key(n)),
            live,
        ) && w != key
        {
            return Err(what("API key", key, w));
        }
        for a in acked {
            match a {
                Ack::Device(m, at) if *m == n => {
                    let remembered = auth.remembered(user, *at, &rules).map_err(store)?;
                    if remembered != live {
                        return Err(what("remembered device", remembered, live));
                    }
                }
                Ack::Link(m, at) if *m == n => {
                    // The site's rule: made after the secrets last changed,
                    // for an account that may sign in.
                    let link = *at > changed && may;
                    if link != live {
                        return Err(what("reset link", link, live));
                    }
                }
                _ => {}
            }
        }
    }
    let third = sessions.contains(&address(3));
    seen_sessions += usize::from(third);
    let wanted = match ended(3) {
        Some(true) => Some(false),
        None => None,
        Some(false) => want(
            pushed(acked, &Ack::ChangeTry),
            pushed(acked, &Ack::Changed),
            generation == 3,
        ),
    };
    if let Some(w) = wanted
        && w != third
    {
        return Err(format!(
            "password {generation} works and the change's own session {}",
            if third { "is there" } else { "is not" }
        ));
    }
    // Sessions 4 to 6: listed and their tokens valid alike, and gone once a
    // commit that ends them landed.
    for n in 4u8..=6 {
        let token = acked.iter().find_map(|a| match a {
            Ack::SignedIn(m, t) if *m == n => Some(t.as_str()),
            _ => None,
        });
        let listed = sessions.contains(&address(n));
        seen_sessions += usize::from(listed);
        let valid = match token {
            Some(t) => auth.session_of(t).map_err(store)?.is_some(),
            None => listed,
        };
        if valid != listed {
            return Err(format!(
                "session {n} is {} and its token {}",
                if listed { "listed" } else { "not listed" },
                if valid { "works" } else { "does not" }
            ));
        }
        let wanted = match ended(n) {
            Some(true) => Some(false),
            None => None,
            Some(false) => want(
                pushed(acked, &Ack::SessionTry(n)),
                token.is_some(),
                generation == 3,
            ),
        };
        if let Some(w) = wanted
            && w != listed
        {
            return Err(format!(
                "password {generation} works and session {n} {}",
                if listed { "still works" } else { "does not" }
            ));
        }
    }
    // Device 5 goes in the sign-out everywhere's commit, with the sessions:
    // never sessions ended and the device still skipping the code.
    if let Some(at) = acked.iter().find_map(|a| match a {
        Ack::Device(5, at) => Some(*at),
        _ => None,
    }) {
        let remembered = auth.remembered(user, at, &rules).map_err(store)?;
        let fifth = sessions.contains(&address(5));
        if pushed(acked, &Ack::Everywhere) {
            if remembered {
                return Err("the sign-out everywhere returned and device 5 skips the code".into());
            }
        } else if pushed(acked, &Ack::EverywhereTry) {
            if !disabled && remembered != fifth {
                return Err(format!(
                    "during the sign-out everywhere, session 5 is {} and device 5 {}",
                    if fifth { "there" } else { "gone" },
                    if remembered {
                        "skips the code"
                    } else {
                        "does not"
                    }
                ));
            }
        } else if !remembered {
            return Err("device 5 is forgotten before the sign-out everywhere".into());
        }
    }
    // Device 6: forgotten once the disable returned. Between its commits
    // (suspended, records or devices not yet), counted.
    if let Some(at) = acked.iter().find_map(|a| match a {
        Ack::Device(6, at) => Some(*at),
        _ => None,
    }) {
        let remembered = auth.remembered(user, at, &rules).map_err(store)?;
        if pushed(acked, &Ack::Disabled) && remembered {
            return Err("the disable returned and device 6 skips the code".into());
        }
        if !pushed(acked, &Ack::DisableTry) && !remembered {
            return Err("device 6 is forgotten before the disable".into());
        }
        if pushed(acked, &Ack::DisableTry) && !pushed(acked, &Ack::Disabled) && suspended {
            count(format!(
                "disable under way, suspended, device 6 {}",
                if remembered {
                    "still remembered"
                } else {
                    "forgotten"
                }
            ));
        }
    }
    // A sign-out everywhere ends the change's session 3 and session 5 in
    // one commit: both still there, or neither.
    if pushed(acked, &Ack::EverywhereTry)
        && !pushed(acked, &Ack::Everywhere)
        && !suspended
        && third != sessions.contains(&address(5))
    {
        return Err("the sign-out everywhere ended one of sessions 3 and 5, not both".into());
    }
    // A sign-in cut off part-way may leave its session listed with no
    // address; its token never left the call.
    let half_session =
        (4u8..=6).any(|n| {
            pushed(acked, &Ack::SessionTry(n))
                && !acked
                    .iter()
                    .any(|a| matches!(a, Ack::SignedIn(m, _) if *m == n))
                && ended(n) == Some(false)
        }) || [1u8, 2].iter().any(|&n| {
            usize::from(n) == generation
                && pushed(acked, &Ack::SessionTry(n))
                && !pushed(acked, &Ack::Session(n))
        }) || (generation == 3 && pushed(acked, &Ack::ChangeTry) && !pushed(acked, &Ack::Changed));
    let unnamed = sessions.iter().filter(|a| a.is_empty()).count();
    if half_session && unnamed == 1 {
        seen_sessions += 1;
    }
    if seen_sessions != sessions.len() {
        return Err(format!("sessions the workload never made: {sessions:?}"));
    }
    if seen_keys != keys.len() {
        return Err(format!("API keys the workload never made: {keys:?}"));
    }
    Ok(generation)
}

/// Two-step sign-in whole on both sides or off on both: the account page
/// (read first, since a sign-in sets it to match nex-db) and what a
/// sign-in asks. On or off, as the steps that returned allow.
fn two_step(
    auth: &NexAuth,
    acked: &[Ack],
    user: UserId,
    password: &str,
) -> Result<&'static str, String> {
    let page = auth.totp_on(user).map_err(store)?;
    let step = auth.check_password(EMAIL, password).map_err(store)?;
    let secret = acked.iter().find_map(|a| match a {
        Ack::TotpStarted(s) => Some(s.as_str()),
        _ => None,
    });
    let asks = matches!(step, PasswordStep::Code(_));
    let code = match (asks, secret) {
        (true, Some(secret)) => {
            let first = auth.check_code(user, &totp_now(secret)).map_err(store)?;
            if first == CodeCheck::Code {
                true
            } else {
                // A second crash may have left this step's code used.
                next_step();
                auth.check_code(user, &totp_now(secret)).map_err(store)? == CodeCheck::Code
            }
        }
        _ => false,
    };
    let on = page && asks && code;
    let off = !page && matches!(step, PasswordStep::Done(_));
    if !on && !off {
        return Err(format!(
            "two-step is half on: the account page says {}, the sign-in {}, the app's code {}",
            if page { "on" } else { "off" },
            match step {
                PasswordStep::Code(_) => "asks for a code",
                PasswordStep::Done(_) => "asks for none",
                PasswordStep::Setup(_) => "asks for two-step to be set up",
                PasswordStep::Refused => "is refused",
            },
            if code { "works" } else { "does not" }
        ));
    }
    let confirmed = acked.iter().find_map(|a| match a {
        Ack::Confirmed(codes) => Some(codes),
        _ => None,
    });
    let allowed = match (
        pushed(acked, &Ack::ConfirmTry),
        confirmed.is_some(),
        pushed(acked, &Ack::OffTry),
        pushed(acked, &Ack::Off),
    ) {
        (false, ..) => off,
        (true, false, ..) => true,
        (_, true, false, _) => on,
        (_, true, true, false) => true,
        (_, true, true, true) => off,
    };
    if !allowed {
        return Err(format!(
            "two-step is {}, which the steps that returned rule out",
            if on { "on" } else { "off" }
        ));
    }
    if on && let Some(codes) = confirmed {
        // One of the codes shown; a second crash may have used the first.
        let mut works = false;
        for c in codes.iter().take(3) {
            if auth.check_code(user, c).map_err(store)? == CodeCheck::Recovery {
                works = true;
                break;
            }
        }
        if !works {
            return Err("two-step is on and the recovery codes shown do not work".into());
        }
    }
    Ok(if on { "on" } else { "off" })
}

/// The second account: none (and the email free), or one held or with no
/// role, which may not post; once the sign-up returned, held with the
/// member role.
fn held_sign_up(auth: &NexAuth, acked: &[Ack]) -> Result<String, String> {
    let made = acked.iter().find_map(|a| match a {
        Ack::Registered(u) => Some(UserId(*u)),
        _ => None,
    });
    let known = auth.known(EMAIL_TWO).map_err(store)?;
    let again = |auth: &NexAuth| match auth
        .register_held(EMAIL_TWO, "Two", PASSWORD_TWO)
        .map_err(store)?
    {
        Registered::Made(_) => Ok(()),
        Registered::Taken => {
            Err("the sign-up's email is taken while no account shows it".to_owned())
        }
        other => Err(format!("signing up again: {other:?}")),
    };
    match (made, known) {
        (None, None) => {
            if pushed(acked, &Ack::RegisterTry) {
                again(auth)?;
                return Ok("no sign-up".to_owned());
            }
            Ok("before the sign-up".to_owned())
        }
        (None, Some(two)) => {
            let held = auth.is_held(two).map_err(store)?;
            let roles = auth.role_names(two).map_err(store)?;
            let member = roles.iter().any(|r| r == "member");
            if !held && member {
                return Err("a sign-up can post before it is confirmed".into());
            }
            let was = match (held, roles.is_empty()) {
                (true, true) => "held, no role yet",
                (true, false) => "held",
                (false, _) => "not held, no role",
            };
            if member {
                return Ok(format!("sign-up there, {was}"));
            }
            // Tried again by someone else: taken, and nothing changes.
            match auth
                .register_held(EMAIL_TWO, "Two", "someone else's long password 5")
                .map_err(store)?
            {
                Registered::Taken => {}
                other => return Err(format!("another password signing up again: {other:?}")),
            }
            if auth.is_held(two).map_err(store)? != held
                || auth.role_names(two).map_err(store)? != roles
            {
                return Err("a refused sign-up changed the account".into());
            }
            // Tried again by the same person: finished, held, a member.
            match auth
                .register_held(EMAIL_TWO, "Two", PASSWORD_TWO)
                .map_err(store)?
            {
                Registered::Made(again) if again == two => {}
                other => return Err(format!("signing up again: {other:?}")),
            }
            if !auth.is_held(two).map_err(store)?
                || !auth
                    .role_names(two)
                    .map_err(store)?
                    .iter()
                    .any(|r| r == "member")
            {
                return Err("the sign-up tried again is not held with the member role".into());
            }
            Ok(format!("sign-up there, {was}, finished when tried again"))
        }
        (Some(_), None) => Err("the sign-up returned and its account is not there".into()),
        (Some(a), Some(two)) => {
            if a != two {
                return Err("the sign-up's email names another account".into());
            }
            if !auth.is_held(two).map_err(store)? {
                return Err("the sign-up returned and its account is not held".into());
            }
            if !auth
                .role_names(two)
                .map_err(store)?
                .iter()
                .any(|r| r == "member")
            {
                return Err("the sign-up returned and its account holds no member role".into());
            }
            Ok("signed up, held".to_owned())
        }
    }
}

fn text(e: impl std::fmt::Display) -> String {
    e.to_string()
}
