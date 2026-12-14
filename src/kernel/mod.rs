//! The kernel backend: a real file system on a `dm-log-writes` device.
//!
//! Linux only, and it needs root (through `sudo`, or by running as root),
//! the `dm-log-writes` kernel module, `losetup`, `dmsetup` and the `mkfs`
//! tool of the chosen file system.
//!
//! The workload runs on a real mount with whatever I/O the code under test
//! uses: buffered, direct, `io_uring`, memory maps. Nothing in it is
//! replaced. The `log-writes` target records what reaches the block device,
//! in order: a FUA write when it completes, any other write at the next
//! flush (until then a power cut could lose it), every flush, and each
//! acknowledgement as a mark. The device is then rebuilt as a power cut
//! would have left it and mounted, so the file system replays its journal
//! as it would after one, and the check runs on that mount.
//!
//! # States checked
//!
//! From the first acknowledgement on:
//!
//! - the device after every logged entry (every write, flush, FUA write and
//!   mark);
//! - for each run of writes still in the device's cache before a flush, the
//!   device with only some of them, applied in log order
//!   ([`Kernel::subsets`]);
//! - each write longer than a file system block cut short at a block
//!   boundary ([`Kernel::tears`], [`Kernel::block`]).
//!
//! # A second crash, during recovery
//!
//! Each state is mounted through a `log-writes` target of its own, so what
//! the check writes there (the store's recovery) is logged too. That log is
//! cut the same way, and the check runs again on each state a second power
//! cut could leave, with the same acknowledgements. A check that only reads
//! logs nothing and has no second crash. [`Outage::recovery`] sets the
//! budget and [`Outage::without_recovery_crashes`] turns it off.
//!
//! # A device that fails
//!
//! With [`Kernel::fault`] the device starts refusing writes part-way
//! through the workload. What the store acknowledges after that is checked
//! like everything else, against the device as it stood when it failed.
//!
//! # What it does not cover
//!
//! - A drive that acknowledges a flush and loses the data anyway. Only a
//!   real power cut on real hardware finds that.
//! - File systems other than the one the test ran on, and how a physical
//!   device differs from a loop device.
//!
//! [`Outage::recovery`]: crate::Outage::recovery
//! [`Outage::without_recovery_crashes`]: crate::Outage::without_recovery_crashes
//!
//! The reader and the replay ([`Log`], [`Replayer`]) build on every
//! platform and have no privileged step: a log recorded elsewhere can be
//! replayed with a mount step of the caller's own.

mod log;
mod replay;

#[cfg(target_os = "linux")]
mod device;

use std::{
    fmt, io,
    path::{Path, PathBuf},
};

pub use log::{Entry, Log};
pub use replay::Replayer;

use crate::run::{Acks, Budget, Error, Report};

/// The file system the logged device is formatted with.
///
/// # Examples
///
/// ```
/// use outage::kernel::{FileSystem, Kernel};
///
/// // ext4 unless another one is named.
/// let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage").file_system(FileSystem::Xfs);
/// # let _ = kernel;
/// assert_ne!(FileSystem::Xfs, FileSystem::Ext4);
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FileSystem {
    /// ext4, 4096-byte blocks.
    Ext4,
    /// XFS. The device must be at least 300 MiB (a `mkfs.xfs` rule).
    Xfs,
}

/// What a failing device refuses.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Fails {
    Writes,
    Everything,
}

/// A device that starts failing part-way through the workload. Pass it to
/// [`Kernel::fault`].
///
/// The moment is counted in pushes to [`Acks`]: the device fails as soon as
/// the workload has pushed that many values. To fail an operation part-way,
/// push a value before it starts as well as after it.
///
/// A store that meets this must stop: it may return errors, and it must
/// not acknowledge anything it could not make durable. So the run has other
/// rules than a plain one:
///
/// - the workload may return an error once the device has failed, and the
///   run goes on to the check with what was pushed until then;
/// - the states checked are those from the failure on: the device as it
///   stood then, with any of the writes still in its cache, against every
///   value pushed before and after.
///
/// ```
/// use outage::kernel::{Fault, Kernel};
///
/// // Every write fails once the fifth value has been pushed.
/// let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage").fault(Fault::writes(5));
/// # let _ = kernel;
/// // The same, and the device works again from the seventh push on.
/// let fault = Fault::writes(5).until(7);
/// # let _ = fault;
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Fault {
    pub(crate) fails: Fails,
    pub(crate) after: usize,
    pub(crate) until: Option<usize>,
}

impl Fault {
    /// Every write and every flush fails with an I/O error once the
    /// workload has pushed `pushes` values. Reads still work. (`dm-flakey`
    /// with `error_writes`.)
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::kernel::{Fault, Kernel};
    ///
    /// // Writes and flushes fail once three values have been pushed.
    /// let fault = Fault::writes(3);
    /// assert_ne!(fault, Fault::everything(3));
    /// let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage").fault(fault);
    /// # let _ = kernel;
    /// ```
    #[must_use]
    pub fn writes(pushes: usize) -> Self {
        Self {
            fails: Fails::Writes,
            after: pushes,
            until: None,
        }
    }

    /// Every request fails, reads included, once the workload has pushed
    /// `pushes` values. (`dm-error`.)
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::kernel::Fault;
    ///
    /// // Reads fail too once three values have been pushed.
    /// let fault = Fault::everything(3);
    /// assert_eq!(fault, Fault::everything(3));
    /// assert_ne!(fault, Fault::writes(3));
    /// ```
    #[must_use]
    pub fn everything(pushes: usize) -> Self {
        Self {
            fails: Fails::Everything,
            after: pushes,
            until: None,
        }
    }

    /// The device works again once the workload has pushed `pushes` values
    /// in all. Whatever it refused in between stays lost. A count that is
    /// not above the one the failure starts at is taken as one more than
    /// it.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::kernel::Fault;
    ///
    /// // The device fails once five values have been pushed and works again
    /// // once seven have.
    /// let fault = Fault::writes(5).until(7);
    /// assert_ne!(fault, Fault::writes(5));
    /// // A device cannot work again before it has failed.
    /// assert_eq!(Fault::writes(5).until(2), Fault::writes(5).until(6));
    /// ```
    #[must_use]
    pub fn until(mut self, pushes: usize) -> Self {
        self.until = Some(pushes.max(self.after.saturating_add(1)));
        self
    }
}

/// The kernel backend, configured. Pass it to
/// [`Outage::kernel`](crate::Outage::kernel).
///
/// ```
/// use outage::kernel::{FileSystem, Kernel};
///
/// let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage")
///     .file_system(FileSystem::Xfs)
///     .size(512 << 20)
///     .subsets(64);
/// assert_eq!(kernel.mount_point(), std::path::Path::new("/mnt/outage"));
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
// Off Linux the backend refuses to run, and reads none of this.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
pub struct Kernel {
    pub(crate) work: PathBuf,
    pub(crate) mount: PathBuf,
    pub(crate) fs: FileSystem,
    pub(crate) size: u64,
    pub(crate) log_size: u64,
    pub(crate) subsets: usize,
    pub(crate) tears: usize,
    pub(crate) block: u64,
    pub(crate) fault: Option<Fault>,
    pub(crate) name: String,
}

impl Kernel {
    /// A 512 MiB ext4 device with a 2 GiB log. Its image files are made in
    /// the directory `work`, which needs that much free space (the files are
    /// sparse); the file system is mounted at `mount_point`, which is
    /// created if missing. Both the workload and the check are given
    /// `mount_point`.
    ///
    /// Root attaches, formats and mounts files in `work` by name, so `work`
    /// has to be a directory of the calling user's that nobody else can
    /// write to. It is made with mode 0700 if it is missing; one that
    /// belongs to someone else, or that its group or others can write to,
    /// is refused. One run at a time uses a work directory and a mount
    /// point. Runs in one process take turns by themselves, so kernel tests
    /// of one test binary need no `--test-threads=1`. Two processes need a
    /// work directory and a mount point each: a run that finds something
    /// mounted at `mount_point` stops with an error.
    ///
    /// A run that fails leaves the failing state's image in `work`
    /// ([`Failure::kept_at`](crate::Failure::kept_at)). Everything else
    /// there is scratch, written over by the next run.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::path::Path;
    /// use outage::Outage;
    /// use outage::kernel::Kernel;
    ///
    /// let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage");
    /// assert_eq!(kernel.mount_point(), Path::new("/mnt/outage"));
    /// let outage = Outage::new().kernel(kernel);
    /// # let _ = outage;
    /// ```
    #[must_use]
    pub fn new(work: impl Into<PathBuf>, mount_point: impl Into<PathBuf>) -> Self {
        Self {
            work: work.into(),
            mount: mount_point.into(),
            fs: FileSystem::Ext4,
            size: 512 << 20,
            log_size: 2 << 30,
            subsets: 16,
            tears: 3,
            block: 4096,
            fault: None,
            name: format!("outage-{}", std::process::id()),
        }
    }

    /// Sets the file system.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Outage;
    /// use outage::kernel::{FileSystem, Kernel};
    ///
    /// let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage").file_system(FileSystem::Xfs);
    /// let outage = Outage::new().kernel(kernel);
    /// # let _ = outage;
    /// ```
    #[must_use]
    pub fn file_system(mut self, fs: FileSystem) -> Self {
        self.fs = fs;
        self
    }

    /// Sets the device's size in bytes.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Outage;
    /// use outage::kernel::Kernel;
    ///
    /// // A 1 GiB device.
    /// let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage").size(1 << 30);
    /// let outage = Outage::new().kernel(kernel);
    /// # let _ = outage;
    /// ```
    #[must_use]
    pub fn size(mut self, bytes: u64) -> Self {
        self.size = bytes;
        self
    }

    /// Sets the log's size in bytes. It must hold every byte the workload
    /// writes to the device, plus one sector per logged entry.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Outage;
    /// use outage::kernel::Kernel;
    ///
    /// // An 8 GiB log, for a workload that writes more than 2 GiB.
    /// let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage").log_size(8 << 30);
    /// let outage = Outage::new().kernel(kernel);
    /// # let _ = outage;
    /// ```
    #[must_use]
    pub fn log_size(mut self, bytes: u64) -> Self {
        self.log_size = bytes;
        self
    }

    /// Sets the most subsets looked at for one run of cached writes (default
    /// 16; `0` checks prefix states only). A subset that keeps the run's
    /// first writes and no others is the device after the last of them,
    /// which is checked anyway, so it is not checked a second time.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Outage;
    /// use outage::kernel::Kernel;
    ///
    /// // Up to 64 subsets of each run of cached writes.
    /// let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage").subsets(64);
    /// let outage = Outage::new().kernel(kernel);
    /// # let _ = outage;
    /// ```
    #[must_use]
    pub fn subsets(mut self, cap: usize) -> Self {
        self.subsets = cap;
        self
    }

    /// Sets how many torn states are checked for one logged write (default
    /// 3; `0` tears nothing): the write cut at the first, the middle and
    /// the last block boundary inside it, with everything before it on the
    /// device and nothing after it. Cached writes and FUA writes are both
    /// torn.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Outage;
    /// use outage::kernel::Kernel;
    ///
    /// // No torn writes: a logged write is on the device whole or not at all.
    /// let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage").tears(0);
    /// let outage = Outage::new().kernel(kernel);
    /// # let _ = outage;
    /// ```
    #[must_use]
    pub fn tears(mut self, per_write: usize) -> Self {
        self.tears = per_write;
        self
    }

    /// Sets the unit a torn write is cut at, in bytes: the part of a write
    /// the device takes whole or not at all. The default is 4096, the
    /// block size of both file systems here, so a write of one block is
    /// never torn and a longer one is cut between blocks.
    ///
    /// `512` (or `0`, the device's sector size) tears inside a block. That
    /// is the test for a store that says it survives a torn sector, and it
    /// tears the file system's own blocks as well: a file system that does
    /// not mount afterwards is reported as a failing state like any other.
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Outage;
    /// use outage::kernel::Kernel;
    ///
    /// // Tear inside a block, at each 512-byte sector.
    /// let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage").block(512);
    /// let outage = Outage::new().kernel(kernel);
    /// # let _ = outage;
    /// ```
    #[must_use]
    pub fn block(mut self, bytes: u64) -> Self {
        self.block = bytes;
        self
    }

    /// Makes the device fail part-way through the workload. See [`Fault`].
    ///
    /// # Examples
    ///
    /// ```
    /// use outage::Outage;
    /// use outage::kernel::{Fault, Kernel};
    ///
    /// // Every request fails once the workload has pushed two values.
    /// let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage").fault(Fault::everything(2));
    /// let outage = Outage::new().kernel(kernel);
    /// # let _ = outage;
    /// ```
    #[must_use]
    pub fn fault(mut self, fault: Fault) -> Self {
        self.fault = Some(fault);
        self
    }

    /// Where the file system is mounted.
    ///
    /// # Examples
    ///
    /// ```
    /// use std::path::Path;
    /// use outage::kernel::Kernel;
    ///
    /// let kernel = Kernel::new("/tmp/outage-work", "/mnt/outage");
    /// // The workload and the check are both given this path.
    /// assert_eq!(kernel.mount_point(), Path::new("/mnt/outage"));
    /// ```
    #[must_use]
    pub fn mount_point(&self) -> &Path {
        &self.mount
    }
}

/// What a push to [`Acks`] does on the kernel backend: a mark in the
/// device's log, and at the pushes a [`Fault`] names, the switch.
#[derive(Debug)]
pub(crate) struct Marks {
    // Off Linux nothing makes one of these.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    name: String,
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    fault: Option<Fault>,
    /// The device whose table the fault replaces, and its size in sectors.
    #[cfg_attr(not(target_os = "linux"), allow(dead_code))]
    top: Option<(String, String)>,
}

impl Marks {
    /// Called with the number of the value being pushed, from 0.
    #[cfg(target_os = "linux")]
    pub(crate) fn pushed(&mut self, number: usize) -> io::Result<()> {
        device::mark(&self.name, &format!("a{number}"))?;
        self.switch(number + 1)
    }

    /// Fails or heals the device if `pushes` is the count the fault names.
    #[cfg(target_os = "linux")]
    fn switch(&self, pushes: usize) -> io::Result<()> {
        let (Some(fault), Some((top, sectors))) = (&self.fault, &self.top) else {
            return Ok(());
        };
        if pushes == fault.after {
            device::fail(top, &self.name, sectors, fault.fails)?;
        }
        if Some(pushes) == fault.until {
            device::heal(top, &self.name, sectors)?;
        }
        Ok(())
    }

    #[cfg(not(target_os = "linux"))]
    pub(crate) fn pushed(&mut self, _number: usize) -> io::Result<()> {
        Err(io::Error::new(
            io::ErrorKind::Unsupported,
            "outage: the kernel backend runs on Linux only",
        ))
    }
}

#[cfg(target_os = "linux")]
pub(crate) fn run<A, W, C, EW, EC>(
    kernel: &Kernel,
    seed: u64,
    recovery: Option<Budget>,
    workload: W,
    check: C,
) -> Result<Report, Error>
where
    W: FnOnce(&Path, &mut Acks<A>) -> Result<(), EW>,
    C: Fn(&Path, &[A]) -> Result<(), EC>,
    EW: fmt::Display,
    EC: fmt::Display,
{
    use crate::run::Marker;

    // One run at a time in a process: the devices are named for the
    // process, and tests of one binary share a mount point more often than
    // not. A second run waits here for the first.
    static TURN: std::sync::Mutex<()> = std::sync::Mutex::new(());
    let _turn = TURN
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);

    // Root commands are given these paths: checked, absolute, so that none
    // can be read as an option, and without a link on the way, so that
    // what was checked is what the commands reach.
    let (work, mount) = device::checked(kernel)?;
    let kernel = &Kernel {
        work,
        mount,
        ..kernel.clone()
    };
    let device = device::Device::create(kernel)?;
    let marks = Marks {
        name: kernel.name.clone(),
        fault: kernel.fault,
        top: device.top(),
    };
    // A device that fails before the first push fails now.
    marks.switch(0)?;
    let mut acks = Acks::new(Marker::Device(marks));
    let done = workload(&kernel.mount, &mut acks);
    let pushed = acks.len();
    let log_path = device.finish()?;
    let failed = kernel.fault.is_some_and(|fault| pushed >= fault.after);
    match done {
        Ok(()) => {}
        // The store stopped when its device failed, as it should.
        Err(_) if failed => {}
        Err(e) => return Err(Error::Workload(e.to_string())),
    }
    let acks = acks.finish()?;
    if acks.is_empty() {
        return Err(Error::NoAcknowledgement);
    }
    if let (Some(fault), false) = (kernel.fault, failed) {
        return Err(Error::Io(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "outage: the device was set to fail after {} pushes and the workload pushed {pushed}",
                fault.after
            ),
        )));
    }
    let log = Log::open(&log_path)?;
    let replayer = Replayer::new(&kernel.work, kernel.size)
        .subsets(kernel.subsets)
        .tears(kernel.tears)
        .block(kernel.block)
        .seed(seed);
    // A state that will not unmount says nothing about the code under
    // test: the run stops with the error, not with a failure. What the
    // check said about the state goes into the error.
    let stuck: std::cell::RefCell<Option<(io::Error, Option<String>)>> =
        std::cell::RefCell::new(None);
    let mut check_image = |image: &Path, acked: &[A]| {
        device::mount_image(image, &kernel.mount, kernel.fs)
            .map_err(|e| format!("the file system does not mount: {e}"))?;
        let checked = crate::run::guarded(&kernel.mount, acked, &check);
        if let Err(e) = device::unmount(&kernel.mount) {
            *stuck.borrow_mut() = Some((e, checked.err()));
            return Err("could not unmount the state".to_owned());
        }
        checked
    };
    let mut recover = |image: &Path, acked: &[A]| {
        device::logged_check(kernel, image, || {
            crate::run::guarded(&kernel.mount, acked, &check)
        })
    };
    let explored = replay::Explore {
        replayer: &replayer,
        log: &log,
        acks: &acks,
        from: kernel.fault.map(|_| replay::FAULT),
        note: kernel.fault.map(|fault| {
            format!(
                "the device failed {} once {} values had been pushed{}",
                match fault.fails {
                    Fails::Writes => "every write and flush",
                    Fails::Everything => "every request",
                },
                fault.after,
                match fault.until {
                    Some(until) => format!(", and worked again from push {until} on"),
                    None => String::new(),
                }
            )
        }),
        second: recovery,
        stuck: &|| stuck.borrow().is_some(),
    }
    .run(&mut check_image, &mut recover);
    match stuck.take() {
        Some((e, said)) => Err(Error::Io(io::Error::new(
            e.kind(),
            format!(
                "outage: could not unmount the state: {e}. It is still mounted at {}: \
                 `umount` it, then `losetup -a` shows the loop device it holds. Its image \
                 was not kept{}",
                kernel.mount.display(),
                match said {
                    Some(said) => format!("; the check had rejected the state: {said}"),
                    None => String::new(),
                }
            ),
        ))),
        None => explored,
    }
}

#[cfg(not(target_os = "linux"))]
pub(crate) fn run<A, W, C, EW, EC>(
    _kernel: &Kernel,
    _seed: u64,
    _recovery: Option<Budget>,
    _workload: W,
    _check: C,
) -> Result<Report, Error>
where
    W: FnOnce(&Path, &mut Acks<A>) -> Result<(), EW>,
    C: Fn(&Path, &[A]) -> Result<(), EC>,
    EW: fmt::Display,
    EC: fmt::Display,
{
    Err(Error::Unsupported(
        "the kernel backend needs Linux with dm-log-writes; here, use the in-process backend, or \
         outage::dry_run to run the workload and the check with no crash",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_kernel_builder_keeps_what_it_is_given() {
        let k = Kernel::new("w", "m")
            .file_system(FileSystem::Xfs)
            .size(1)
            .log_size(2)
            .subsets(3)
            .tears(4)
            .block(4096)
            .fault(Fault::everything(9).until(2));
        assert_eq!(
            (k.fs, k.size, k.log_size, k.subsets, k.tears, k.block),
            (FileSystem::Xfs, 1, 2, 3, 4, 4096)
        );
        // A device cannot work again before it has failed.
        assert_eq!(k.fault.map(|f| (f.after, f.until)), Some((9, Some(10))));
        assert_eq!(Fault::writes(5).until(7).until, Some(7));
        let plain = Kernel::new("w", "m");
        assert_eq!((plain.tears, plain.block, plain.fault), (3, 4096, None));
        assert_eq!(k.mount_point(), Path::new("m"));
        assert!(k.name.starts_with("outage-"));
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn test_kernel_backend_off_linux_is_unsupported_and_runs_nothing() {
        let ran = std::cell::Cell::new(false);
        let result = crate::Outage::new().kernel(Kernel::new("w", "m")).run(
            |_, _: &mut Acks<()>| {
                ran.set(true);
                Ok::<(), String>(())
            },
            |_, _| Ok::<(), String>(()),
        );
        assert!(matches!(result, Err(Error::Unsupported(_))));
        assert!(!ran.get());
        let mut marks = Marks {
            name: "x".to_owned(),
            fault: None,
            top: None,
        };
        assert!(marks.pushed(0).is_err());
    }
}
