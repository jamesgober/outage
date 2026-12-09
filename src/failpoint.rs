//! Named points where a test makes the code under test fail.
//!
//! The code under test calls [`hit`] at a point it wants tests to reach:
//!
//! ```
//! fn publish() -> std::io::Result<()> {
//!     // In a real crate this line sits behind `#[cfg(outage)]`.
//!     outage::failpoint::hit("publish.before_rename")?;
//!     Ok(())
//! }
//!
//! // Nothing armed: the point does nothing.
//! assert!(publish().is_ok());
//!
//! // Armed for this thread until the scope is dropped.
//! let mut scope = outage::failpoint::scope();
//! scope.arm(
//!     "publish.before_rename",
//!     outage::failpoint::When::Nth(2),
//!     outage::failpoint::Action::Error(std::io::ErrorKind::Other),
//! );
//! assert!(publish().is_ok());
//! assert!(publish().is_err());
//! assert!(publish().is_ok());
//! assert_eq!(scope.hits("publish.before_rename"), 3);
//! ```
//!
//! Points fire in the workload, not in the check. A scope armed around
//! [`Outage::run`](crate::Outage::run) or [`check`](crate::check) is quiet
//! while the check closure runs, on the thread that runs it: the check
//! reads a disk after a crash, and a failure injected there would be a
//! second fault nobody asked for. Hits are not counted there either.
//!
//! A point armed with [`scope`] fires only on the thread that armed it, so
//! tests running in parallel do not see each other's points. Code that
//! reaches a point on another thread needs [`global_scope`], which every
//! thread sees; only one global scope exists at a time, and a second one
//! waits for the first to be dropped.
//!
//! Triggers count hits. There is no probability, so a run repeats exactly.
//!
//! With nothing armed anywhere in the process, [`hit`] is one atomic load.
//! To keep even that out of a release build, put the call behind
//! `#[cfg(outage)]` as the crate documentation shows.

use std::{
    cell::{Cell, RefCell},
    io,
    marker::PhantomData,
    sync::{
        Mutex, MutexGuard, PoisonError,
        atomic::{AtomicU64, AtomicUsize, Ordering},
    },
};

/// When an armed point fires, counted in hits of that point since it was
/// armed. The first hit is hit 1.
///
/// # Examples
///
/// ```
/// use std::io::ErrorKind;
/// use outage::failpoint::{self, Action, When};
///
/// let mut scope = failpoint::scope();
/// scope.arm("wal.sync", When::First(2), Action::Error(ErrorKind::Other));
/// // Four hits, one after the other.
/// let fired = [1, 2, 3, 4].map(|_| failpoint::hit("wal.sync").is_err());
/// assert_eq!(fired, [true, true, false, false]);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum When {
    /// On every hit.
    Always,
    /// On hit `n` only.
    Nth(u64),
    /// On hit `n` and every hit after it.
    From(u64),
    /// On the first `n` hits.
    First(u64),
}

impl When {
    fn fires(self, hit: u64) -> bool {
        match self {
            When::Always => true,
            When::Nth(n) => hit == n,
            When::From(n) => hit >= n,
            When::First(n) => hit <= n,
        }
    }
}

/// What an armed point does when it fires.
///
/// # Examples
///
/// ```
/// use std::io::ErrorKind;
/// use outage::failpoint::{self, Action, When};
///
/// let full = Action::Error(ErrorKind::StorageFull);
/// let mut scope = failpoint::scope();
/// scope.arm("wal.append", When::Always, full);
/// let error = failpoint::hit("wal.append").unwrap_err();
/// assert_eq!(error.kind(), ErrorKind::StorageFull);
/// assert!(error.to_string().contains("wal.append"));
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Action {
    /// [`hit`] returns an error of this kind. Its message names the point.
    Error(io::ErrorKind),
}

#[derive(Debug)]
struct Point {
    id: u64,
    name: String,
    when: When,
    action: Action,
    hits: u64,
}

/// Points armed anywhere in the process. Zero is the fast path of [`hit`].
static ARMED: AtomicUsize = AtomicUsize::new(0);
static NEXT_ID: AtomicU64 = AtomicU64::new(1);
/// Points every thread sees.
static GLOBAL: Mutex<Vec<Point>> = Mutex::new(Vec::new());
/// Held by the one live global scope.
static GLOBAL_TURN: Mutex<()> = Mutex::new(());

thread_local! {
    static LOCAL: RefCell<Vec<Point>> = const { RefCell::new(Vec::new()) };
    /// Above zero while a check runs on this thread: no point fires.
    static QUIET: Cell<u32> = const { Cell::new(0) };
}

/// While this lives, no point fires on the thread that made it and no hit
/// is counted there.
pub(crate) struct Quiet(PhantomData<*const ()>);

/// Makes every point quiet on this thread until the guard is dropped.
pub(crate) fn quiet() -> Quiet {
    QUIET.with(|q| q.set(q.get() + 1));
    Quiet(PhantomData)
}

impl Drop for Quiet {
    fn drop(&mut self) {
        QUIET.with(|q| q.set(q.get().saturating_sub(1)));
    }
}

fn global() -> MutexGuard<'static, Vec<Point>> {
    GLOBAL.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Counts the hit on every point named `name` in `points`; the action of the
/// first one that fires.
fn count(points: &mut [Point], name: &str) -> Option<Action> {
    let mut fired = None;
    for p in points.iter_mut().filter(|p| p.name == name) {
        p.hits = p.hits.saturating_add(1);
        if fired.is_none() && p.when.fires(p.hits) {
            fired = Some(p.action);
        }
    }
    fired
}

/// Reaches the point `name`.
///
/// Returns `Ok(())` unless a test armed the point and its trigger matches
/// this hit.
///
/// # Examples
///
/// ```
/// use std::io::ErrorKind;
/// use outage::failpoint::{self, Action, When};
///
/// fn flush() -> std::io::Result<()> {
///     failpoint::hit("store.flush")?;
///     // The real flush goes here.
///     Ok(())
/// }
///
/// // Nothing is armed, so the point does nothing.
/// assert!(flush().is_ok());
///
/// let mut scope = failpoint::scope();
/// scope.arm("store.flush", When::Always, Action::Error(ErrorKind::Other));
/// assert!(flush().is_err());
/// ```
///
/// # Errors
///
/// The armed [`Action::Error`] kind, with a message naming the point.
#[inline]
pub fn hit(name: &str) -> io::Result<()> {
    if ARMED.load(Ordering::Relaxed) == 0 {
        return Ok(());
    }
    hit_armed(name)
}

#[cold]
fn hit_armed(name: &str) -> io::Result<()> {
    if QUIET.with(Cell::get) > 0 {
        return Ok(());
    }
    let local = LOCAL.with(|l| count(&mut l.borrow_mut(), name));
    let fired = match local {
        Some(action) => Some(action),
        None => count(&mut global(), name),
    };
    match fired {
        None => Ok(()),
        Some(Action::Error(kind)) => Err(io::Error::new(kind, format!("failpoint `{name}` fired"))),
    }
}

/// Armed points that are disarmed together when this is dropped.
///
/// Made by [`scope`] (this thread only) or [`global_scope`] (every thread).
///
/// # Examples
///
/// ```
/// use std::io::ErrorKind;
/// use outage::failpoint::{self, Action, When};
///
/// {
///     let mut scope = failpoint::scope();
///     scope.arm("index.write", When::Always, Action::Error(ErrorKind::Other));
///     assert!(failpoint::hit("index.write").is_err());
/// }
/// // The scope is gone, and the point is quiet again.
/// assert!(failpoint::hit("index.write").is_ok());
/// ```
#[derive(Debug)]
pub struct Scope {
    turn: Option<MutexGuard<'static, ()>>,
    ids: Vec<u64>,
    /// A thread scope's points live in the arming thread's storage.
    not_send: PhantomData<*const ()>,
}

/// Starts a scope whose points fire only on the calling thread.
///
/// # Examples
///
/// ```
/// use std::io::ErrorKind;
/// use outage::failpoint::{self, Action, When};
///
/// let mut scope = failpoint::scope();
/// scope.arm("page.read", When::Always, Action::Error(ErrorKind::Other));
/// assert!(failpoint::hit("page.read").is_err());
/// // Another thread reaches the same point and nothing happens.
/// let elsewhere = std::thread::spawn(|| failpoint::hit("page.read").is_ok());
/// assert!(elsewhere.join().unwrap());
/// ```
#[must_use = "points are disarmed when the scope is dropped"]
pub fn scope() -> Scope {
    Scope {
        turn: None,
        ids: Vec::new(),
        not_send: PhantomData,
    }
}

/// Starts a scope whose points fire on every thread.
///
/// Only one global scope exists at a time: this call waits until any other
/// is dropped. Two tests that both need one therefore run one after the
/// other, and every other test runs in parallel as usual.
///
/// # Examples
///
/// ```
/// use std::io::ErrorKind;
/// use outage::failpoint::{self, Action, When};
///
/// let mut scope = failpoint::global_scope();
/// scope.arm("flusher.run", When::Always, Action::Error(ErrorKind::Other));
/// // A thread the store started reaches the point, and it fires there.
/// let flusher = std::thread::spawn(|| failpoint::hit("flusher.run").is_err());
/// assert!(flusher.join().unwrap());
/// assert_eq!(scope.hits("flusher.run"), 1);
/// ```
#[must_use = "points are disarmed when the scope is dropped"]
pub fn global_scope() -> Scope {
    Scope {
        turn: Some(GLOBAL_TURN.lock().unwrap_or_else(PoisonError::into_inner)),
        ids: Vec::new(),
        not_send: PhantomData,
    }
}

impl Scope {
    /// Arms the point `name`: it fires as `when` says and then does `action`.
    ///
    /// Arming a name twice gives two triggers on the same point; each counts
    /// hits from when it was armed, and the first armed one that fires wins.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::io::ErrorKind;
    /// use outage::failpoint::{self, Action, When};
    ///
    /// // Two triggers on one point: the first hit and the third.
    /// let mut scope = failpoint::scope();
    /// scope
    ///     .arm("db.open", When::Nth(1), Action::Error(ErrorKind::NotFound))
    ///     .arm("db.open", When::Nth(3), Action::Error(ErrorKind::Other));
    /// let open = || failpoint::hit("db.open").map_err(|e| e.kind());
    /// assert_eq!(open(), Err(ErrorKind::NotFound));
    /// assert_eq!(open(), Ok(()));
    /// assert_eq!(open(), Err(ErrorKind::Other));
    /// ```
    pub fn arm(&mut self, name: &str, when: When, action: Action) -> &mut Self {
        let id = NEXT_ID.fetch_add(1, Ordering::Relaxed);
        let point = Point {
            id,
            name: name.to_owned(),
            when,
            action,
            hits: 0,
        };
        if self.turn.is_some() {
            global().push(point);
        } else {
            LOCAL.with(|l| l.borrow_mut().push(point));
        }
        self.ids.push(id);
        let _ = ARMED.fetch_add(1, Ordering::Relaxed);
        self
    }

    /// How many times the point `name` was reached since this scope armed it
    /// (the largest count, if it was armed more than once). Zero if this
    /// scope never armed it.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::{
    ///     io::{ErrorKind, Write},
    ///     path::Path,
    /// };
    /// use outage::{
    ///     failpoint::{self, Action, When},
    ///     fs,
    /// };
    ///
    /// fn read_value(dir: &Path) -> std::io::Result<Vec<u8>> {
    ///     failpoint::hit("store.read")?;
    ///     fs::read(dir.join("value"))
    /// }
    ///
    /// let mut scope = failpoint::scope();
    /// scope.arm("store.read", When::Nth(2), Action::Error(ErrorKind::Other));
    /// let report = outage::check(
    ///     |dir, acks| {
    ///         let mut file = fs::File::create(dir.join("value"))?;
    ///         file.write_all(b"42")?;
    ///         file.sync_all()?;
    ///         fs::File::open(dir)?.sync_all()?;
    ///         assert_eq!(read_value(dir)?, b"42");
    ///         acks.push("value is 42");
    ///         std::io::Result::Ok(())
    ///     },
    ///     |dir, _acked: &[&str]| match read_value(dir) {
    ///         Ok(bytes) if bytes == b"42" => Ok(()),
    ///         other => Err(format!("value is {other:?}")),
    ///     },
    /// )
    /// .unwrap();
    /// assert!(report.states_checked > 0);
    /// // The workload reached the point once. The check reached it on every
    /// // state it ran on, and points are quiet there: not counted, not fired.
    /// assert_eq!(scope.hits("store.read"), 1);
    /// assert_eq!(scope.hits("store.write"), 0);
    /// ```
    #[must_use]
    pub fn hits(&self, name: &str) -> u64 {
        let most = |points: &[Point]| {
            points
                .iter()
                .filter(|p| p.name == name && self.ids.contains(&p.id))
                .map(|p| p.hits)
                .max()
                .unwrap_or(0)
        };
        if self.turn.is_some() {
            most(&global())
        } else {
            LOCAL.with(|l| most(&l.borrow()))
        }
    }
}

impl Drop for Scope {
    fn drop(&mut self) {
        let ids = std::mem::take(&mut self.ids);
        if self.turn.is_some() {
            global().retain(|p| !ids.contains(&p.id));
        } else {
            LOCAL.with(|l| l.borrow_mut().retain(|p| !ids.contains(&p.id)));
        }
        let _ = ARMED.fetch_sub(ids.len(), Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use super::{Action, When, global_scope, hit, scope};

    #[test]
    fn test_hit_unarmed_returns_ok() {
        assert!(hit("failpoint.tests.unarmed").is_ok());
    }

    #[test]
    fn test_when_triggers_count_from_one() {
        assert!(When::Always.fires(1));
        assert!(!When::Nth(2).fires(1) && When::Nth(2).fires(2) && !When::Nth(2).fires(3));
        assert!(!When::From(3).fires(2) && When::From(3).fires(3) && When::From(3).fires(9));
        assert!(When::First(2).fires(2) && !When::First(2).fires(3));
    }

    #[test]
    fn test_scope_arm_fires_as_configured_and_disarms_on_drop() {
        let name = "failpoint.tests.scoped";
        {
            let mut s = scope();
            let _ = s.arm(name, When::Nth(2), Action::Error(ErrorKind::StorageFull));
            assert!(hit(name).is_ok());
            let err = hit(name).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::StorageFull);
            assert!(err.to_string().contains(name));
            assert!(hit(name).is_ok());
            assert_eq!(s.hits(name), 3);
            assert_eq!(s.hits("failpoint.tests.other"), 0);
        }
        assert!(hit(name).is_ok());
    }

    #[test]
    fn test_scope_is_not_seen_by_another_thread() {
        let name = "failpoint.tests.thread";
        let mut s = scope();
        let _ = s.arm(name, When::Always, Action::Error(ErrorKind::Other));
        assert!(hit(name).is_err());
        let other = std::thread::spawn(move || hit(name).is_ok())
            .join()
            .unwrap();
        assert!(other, "a thread scope leaked to another thread");
    }

    #[test]
    fn test_global_scope_is_seen_by_another_thread() {
        let name = "failpoint.tests.global";
        let mut s = global_scope();
        let _ = s.arm(name, When::Always, Action::Error(ErrorKind::Other));
        let other = std::thread::spawn(move || hit(name).is_err())
            .join()
            .unwrap();
        assert!(other);
        assert_eq!(s.hits(name), 1);
        drop(s);
        assert!(hit(name).is_ok());
    }

    #[test]
    fn test_first_fires_on_the_first_hits_only() {
        fn step() -> std::io::Result<u32> {
            hit("failpoint.tests.first")?;
            Ok(1)
        }
        assert_eq!(step().unwrap(), 1);
        let mut s = scope();
        let _ = s.arm(
            "failpoint.tests.first",
            When::First(1),
            Action::Error(ErrorKind::Other),
        );
        assert!(step().is_err());
        assert_eq!(step().unwrap(), 1);
    }

    #[test]
    fn test_points_are_quiet_and_uncounted_while_a_check_runs() {
        let name = "failpoint.tests.quiet";
        let mut s = scope();
        let _ = s.arm(name, When::Always, Action::Error(ErrorKind::Other));
        assert!(hit(name).is_err());
        {
            let _quiet = super::quiet();
            let _nested = super::quiet();
            assert!(hit(name).is_ok());
        }
        assert!(hit(name).is_err());
        assert_eq!(s.hits(name), 2);
    }
}
