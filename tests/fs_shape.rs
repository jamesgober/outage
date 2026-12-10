//! `outage::fs` has the shape of `std::fs` where a store needs it: the
//! platform's open settings, the checks `std` makes on an open, links, times
//! and canonical paths. Each is tried on a real directory and on a simulated
//! disk.

#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::{
    fmt::Debug,
    io::{self, ErrorKind, Read, Write},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
};

use outage::{Acks, Outage, Report, fs};

// ----- helpers ---------------------------------------------------------------------

/// A real directory for one test, removed when the test ends.
struct Scratch(PathBuf);

impl Scratch {
    fn new(name: &str) -> Self {
        let dir =
            std::env::temp_dir().join(format!("outage-fs-shape-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Runs `body` as the workload of a run, on the simulated disk, and expects
/// the run to pass. An error from `body` fails the run and shows its text.
fn on_a_simulated_disk<W>(body: W) -> Report
where
    W: FnOnce(&Path) -> io::Result<()>,
{
    Outage::new()
        .run(
            |dir: &Path, acks: &mut Acks<()>| {
                // Nothing is made on the real file system at this path.
                expect(std::fs::metadata(dir).is_err(), "the directory is real")?;
                body(dir)?;
                let file = fs::File::create(dir.join("acked"))?;
                file.sync_all()?;
                fs::File::open(dir)?.sync_all()?;
                acks.push(());
                io::Result::Ok(())
            },
            |_: &Path, _: &[()]| Ok::<(), String>(()),
        )
        .unwrap()
}

/// `Ok` if `holds`, or an error that says what did not.
fn expect(holds: bool, what: &str) -> io::Result<()> {
    if holds {
        Ok(())
    } else {
        Err(io::Error::other(format!("not so: {what}")))
    }
}

/// `Ok` if `got` is an error of `kind`, or an error that says what it was.
fn expect_kind<T: Debug>(got: io::Result<T>, kind: ErrorKind, what: &str) -> io::Result<()> {
    match got {
        Err(e) if e.kind() == kind => Ok(()),
        other => Err(io::Error::other(format!(
            "{what}: expected {kind:?}, got {other:?}"
        ))),
    }
}

/// A fixed time, far from now, in whole seconds.
fn a_time() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_000_000_000)
}

/// Makes a symbolic link; whether one was made.
#[cfg(unix)]
fn symlink(original: &Path, link: &Path) -> bool {
    std::os::unix::fs::symlink(original, link).unwrap();
    true
}

/// Makes a symbolic link; whether one was made. Windows lets only some
/// accounts make one.
#[cfg(windows)]
fn symlink(original: &Path, link: &Path) -> bool {
    std::os::windows::fs::symlink_file(original, link).is_ok()
}

// ----- the checks `std` makes on an open -------------------------------------------

/// The option sets `std` refuses before it asks the file system, and two it
/// accepts. The same on a real directory and on a simulated disk.
fn invalid_option_sets_are_refused(dir: &Path) -> io::Result<()> {
    let existing = dir.join("existing");
    let missing = dir.join("missing");
    fs::write(&existing, b"hello")?;

    expect_kind(
        fs::OpenOptions::new()
            .append(true)
            .truncate(true)
            .open(&existing),
        ErrorKind::InvalidInput,
        "append with truncate",
    )?;
    expect_kind(
        fs::OpenOptions::new()
            .write(true)
            .append(true)
            .truncate(true)
            .create(true)
            .open(&existing),
        ErrorKind::InvalidInput,
        "write and append with truncate",
    )?;
    expect_kind(
        fs::OpenOptions::new()
            .read(true)
            .truncate(true)
            .open(&existing),
        ErrorKind::InvalidInput,
        "truncate without write",
    )?;
    expect_kind(
        fs::OpenOptions::new()
            .read(true)
            .create(true)
            .open(&missing),
        ErrorKind::InvalidInput,
        "create without write or append",
    )?;
    expect_kind(
        fs::OpenOptions::new()
            .read(true)
            .create_new(true)
            .open(&missing),
        ErrorKind::InvalidInput,
        "create_new without write or append",
    )?;
    expect_kind(
        fs::OpenOptions::new().open(&existing),
        ErrorKind::InvalidInput,
        "no access at all",
    )?;
    expect(
        fs::read(&existing)? == b"hello",
        "a refused open kept the bytes",
    )?;
    expect(!fs::exists(&missing)?, "a refused open made no file")?;

    // `create_new` makes the file, so `truncate` is not looked at.
    let mut made = fs::OpenOptions::new()
        .append(true)
        .truncate(true)
        .create_new(true)
        .open(dir.join("made"))?;
    made.write_all(b"ab")?;
    drop(made);
    // Append gives the write access that `create` needs.
    let mut log = fs::OpenOptions::new()
        .append(true)
        .create(true)
        .open(dir.join("made"))?;
    log.write_all(b"cd")?;
    drop(log);
    expect(
        fs::read(dir.join("made"))? == b"abcd",
        "append after create_new",
    )
}

#[test]
fn test_open_with_an_invalid_option_set_on_a_real_path_is_invalid_input() {
    let scratch = Scratch::new("invalid-options");
    invalid_option_sets_are_refused(scratch.path()).unwrap();
}

#[test]
fn test_open_with_an_invalid_option_set_on_a_simulated_disk_is_invalid_input() {
    let _ = on_a_simulated_disk(invalid_option_sets_are_refused);
}

// ----- the platform's open settings ------------------------------------------------

#[cfg(windows)]
mod windows_settings {
    use std::os::windows::fs::{MetadataExt, OpenOptionsExt};

    use super::*;

    const GENERIC_READ: u32 = 0x8000_0000;
    const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
    const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
    const SECURITY_IDENTIFICATION: u32 = 0x0001_0000;

    #[test]
    fn test_share_mode_on_a_real_path_blocks_a_second_open() {
        let scratch = Scratch::new("share-mode");
        let path = scratch.path().join("f");
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .share_mode(0)
            .open(&path)
            .unwrap();
        assert!(fs::File::open(&path).is_err());
        drop(file);
        assert!(fs::File::open(&path).is_ok());
    }

    #[test]
    fn test_access_mode_on_a_real_path_replaces_the_access_asked_for() {
        let scratch = Scratch::new("access-mode");
        let path = scratch.path().join("f");
        fs::write(&path, b"hello").unwrap();
        let mut file = fs::OpenOptions::new()
            .write(true)
            .access_mode(GENERIC_READ)
            .open(&path)
            .unwrap();
        assert_eq!(
            file.write(b"x").unwrap_err().kind(),
            ErrorKind::PermissionDenied
        );
        let mut text = String::new();
        let _ = file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "hello");
    }

    #[test]
    fn test_custom_flags_on_a_real_path_reach_the_file_system() {
        let scratch = Scratch::new("custom-flags");
        let path = scratch.path().join("f");
        let file = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
            .open(&path)
            .unwrap();
        assert!(fs::exists(&path).unwrap());
        drop(file);
        assert!(!fs::exists(&path).unwrap());
    }

    #[test]
    fn test_attributes_on_a_real_path_are_set_on_the_new_file() {
        let scratch = Scratch::new("attributes");
        let (hidden, plain) = (scratch.path().join("hidden"), scratch.path().join("plain"));
        let _ = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .attributes(FILE_ATTRIBUTE_HIDDEN)
            .open(&hidden)
            .unwrap();
        let _ = fs::File::create_new(&plain).unwrap();
        let attributes = |path: &Path| std::fs::metadata(path).unwrap().file_attributes();
        assert_ne!(attributes(&hidden) & FILE_ATTRIBUTE_HIDDEN, 0);
        assert_eq!(attributes(&plain) & FILE_ATTRIBUTE_HIDDEN, 0);
    }

    #[test]
    fn test_security_qos_flags_on_a_real_path_open_the_file() {
        let scratch = Scratch::new("security-qos");
        let path = scratch.path().join("f");
        fs::write(&path, b"hello").unwrap();
        let mut file = fs::OpenOptions::new()
            .read(true)
            .security_qos_flags(SECURITY_IDENTIFICATION)
            .open(&path)
            .unwrap();
        let mut text = String::new();
        let _ = file.read_to_string(&mut text).unwrap();
        assert_eq!(text, "hello");
    }

    #[test]
    fn test_windows_settings_on_a_simulated_disk_are_ignored() {
        let _ = on_a_simulated_disk(|dir| {
            let path = dir.join("f");
            let mut file = fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .access_mode(GENERIC_READ)
                .share_mode(0)
                .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
                .attributes(FILE_ATTRIBUTE_HIDDEN)
                .security_qos_flags(SECURITY_IDENTIFICATION)
                .open(&path)?;
            // No access mode: the handle writes, as `write(true)` asked.
            file.write_all(b"hello")?;
            // No share mode: a second handle opens.
            let second = fs::File::open(&path)?;
            drop((file, second));
            // No flags: the file outlives its handles.
            expect(fs::read(&path)? == b"hello", "the file is kept")
        });
    }
}

#[cfg(unix)]
mod unix_settings {
    use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};

    use super::*;

    /// `O_APPEND`, where its value is known without the `libc` crate.
    #[cfg(any(
        target_os = "macos",
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    ))]
    const O_APPEND: Option<i32> = Some(if cfg!(target_os = "macos") {
        0x8
    } else {
        0o2000
    });
    #[cfg(not(any(
        target_os = "macos",
        all(
            target_os = "linux",
            any(target_arch = "x86_64", target_arch = "aarch64")
        )
    )))]
    const O_APPEND: Option<i32> = None;

    #[test]
    fn test_mode_on_a_real_path_sets_the_new_file_permissions() {
        let scratch = Scratch::new("mode");
        let path = scratch.path().join("f");
        let _ = fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&path)
            .unwrap();
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o600);
    }

    #[test]
    fn test_custom_flags_on_a_real_path_reach_the_file_system() {
        let scratch = Scratch::new("custom-flags");
        let path = scratch.path().join("f");
        fs::write(&path, b"ab").unwrap();
        let mut file = fs::OpenOptions::new()
            .write(true)
            .custom_flags(O_APPEND.unwrap_or(0))
            .open(&path)
            .unwrap();
        file.write_all(b"cd").unwrap();
        drop(file);
        // With the flag the write goes to the end; without, to the front.
        let want: &[u8] = if O_APPEND.is_some() { b"abcd" } else { b"cd" };
        assert_eq!(fs::read(&path).unwrap(), want);
    }

    #[test]
    fn test_unix_settings_on_a_simulated_disk_are_ignored() {
        let _ = on_a_simulated_disk(|dir| {
            let path = dir.join("f");
            let mut made = fs::OpenOptions::new()
                .write(true)
                .create_new(true)
                .mode(0o000)
                .open(&path)?;
            made.write_all(b"ab")?;
            drop(made);
            // No permissions: mode zero does not stop a later open. No
            // flags: the write goes to the front, as `write(true)` asked.
            let mut file = fs::OpenOptions::new()
                .write(true)
                .custom_flags(O_APPEND.unwrap_or(0))
                .open(&path)?;
            file.write_all(b"cd")?;
            drop(file);
            expect(fs::read(&path)? == b"cd", "the flag is ignored")
        });
    }
}

// ----- canonicalize ----------------------------------------------------------------

#[test]
fn test_canonicalize_on_a_real_path_is_what_std_answers() {
    let scratch = Scratch::new("canonicalize");
    let dir = scratch.path();
    fs::create_dir(dir.join("sub")).unwrap();
    fs::write(dir.join("a"), b"hello").unwrap();
    let roundabout = dir.join("sub").join("..").join("a");
    let resolved = fs::canonicalize(&roundabout).unwrap();
    assert_eq!(resolved, std::fs::canonicalize(dir.join("a")).unwrap());
    assert!(resolved.is_absolute());
    assert_eq!(
        fs::canonicalize(dir.join("missing")).unwrap_err().kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn test_canonicalize_on_a_simulated_disk_resolves_dots_and_stays_on_the_disk() {
    let _ = on_a_simulated_disk(|dir| {
        fs::create_dir_all(dir.join("sub").join("deep"))?;
        fs::write(dir.join("a"), b"hello")?;
        let roundabout = dir
            .join("sub")
            .join(".")
            .join("deep")
            .join("..")
            .join("..")
            .join("a");
        let resolved = fs::canonicalize(&roundabout)?;
        expect(resolved == dir.join("a"), "dots are resolved")?;
        expect(resolved.is_absolute(), "the answer is absolute")?;
        // The answer is a path on the same disk.
        expect(fs::read(&resolved)? == b"hello", "the answer opens")?;
        expect(
            fs::canonicalize(dir.join("sub").join("deep"))? == dir.join("sub").join("deep"),
            "a directory resolves to itself",
        )?;
        expect(fs::canonicalize(dir)? == dir, "the disk's own directory")?;
        expect_kind(
            fs::canonicalize(dir.join("missing")),
            ErrorKind::NotFound,
            "a missing path",
        )?;
        expect_kind(
            fs::canonicalize(dir.join("sub").join("..").join("missing")),
            ErrorKind::NotFound,
            "a missing path behind dots",
        )
    });
}

// ----- links -----------------------------------------------------------------------

#[test]
fn test_symlink_metadata_on_a_real_file_is_what_metadata_answers() {
    let scratch = Scratch::new("symlink-metadata");
    let dir = scratch.path();
    fs::write(dir.join("a"), b"hello").unwrap();
    let meta = fs::symlink_metadata(dir.join("a")).unwrap();
    assert!(meta.is_file() && !meta.is_dir() && !meta.is_symlink());
    assert!(!meta.file_type().is_symlink());
    assert_eq!(meta.len(), 5);
    let of_dir = fs::symlink_metadata(dir).unwrap();
    assert!(of_dir.is_dir() && !of_dir.is_symlink());
    assert_eq!(
        fs::symlink_metadata(dir.join("missing"))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn test_symlink_on_a_real_path_is_seen_and_not_followed() {
    let scratch = Scratch::new("symlink");
    let dir = scratch.path();
    let (target, link) = (dir.join("a"), dir.join("link"));
    fs::write(&target, b"hello").unwrap();
    if !symlink(&target, &link) {
        // No link to look at.
        return;
    }
    let own = fs::symlink_metadata(&link).unwrap();
    assert!(own.is_symlink() && !own.is_file() && !own.is_dir());
    assert!(own.file_type().is_symlink());
    let followed = fs::metadata(&link).unwrap();
    assert!(followed.is_file() && !followed.is_symlink());
    assert_eq!(followed.len(), 5);
    assert_eq!(fs::read_link(&link).unwrap(), target);
    let entry = fs::read_dir(dir)
        .unwrap()
        .map(Result::unwrap)
        .find(|entry| entry.file_name() == "link")
        .unwrap();
    assert!(entry.file_type().unwrap().is_symlink());
    assert!(entry.metadata().unwrap().is_symlink());
    assert_eq!(
        fs::canonicalize(&link).unwrap(),
        fs::canonicalize(&target).unwrap()
    );
}

#[test]
fn test_symlink_metadata_on_a_simulated_disk_is_what_metadata_answers() {
    let _ = on_a_simulated_disk(|dir| {
        fs::create_dir(dir.join("sub"))?;
        fs::write(dir.join("a"), b"hello")?;
        let meta = fs::symlink_metadata(dir.join("a"))?;
        expect(meta.is_file() && !meta.is_dir(), "a file")?;
        expect(meta.len() == 5, "its length")?;
        expect(
            meta.file_type() == fs::metadata(dir.join("a"))?.file_type(),
            "the kind metadata gives",
        )?;
        expect(
            fs::symlink_metadata(dir.join("sub"))?.is_dir(),
            "a directory",
        )?;
        expect_kind(
            fs::symlink_metadata(dir.join("missing")),
            ErrorKind::NotFound,
            "a missing path",
        )
    });
}

#[test]
fn test_is_symlink_on_a_simulated_disk_is_false() {
    let _ = on_a_simulated_disk(|dir| {
        fs::create_dir(dir.join("sub"))?;
        fs::write(dir.join("a"), b"hello")?;
        for path in [dir.join("a"), dir.join("sub")] {
            for meta in [fs::metadata(&path)?, fs::symlink_metadata(&path)?] {
                expect(!meta.is_symlink(), "metadata is no link")?;
                expect(!meta.file_type().is_symlink(), "its kind is no link")?;
            }
        }
        expect(
            !fs::File::open(dir.join("a"))?.metadata()?.is_symlink(),
            "an open file is no link",
        )?;
        for entry in fs::read_dir(dir)? {
            let entry = entry?;
            expect(!entry.file_type()?.is_symlink(), "an entry is no link")?;
            expect(!entry.metadata()?.is_symlink(), "an entry is no link")?;
        }
        Ok(())
    });
}

#[test]
fn test_hard_link_on_a_real_path_gives_the_file_a_second_name() {
    let scratch = Scratch::new("hard-link");
    let dir = scratch.path();
    fs::write(dir.join("a"), b"hello").unwrap();
    fs::hard_link(dir.join("a"), dir.join("b")).unwrap();
    assert_eq!(fs::read(dir.join("b")).unwrap(), b"hello");
    // One file under two names: a change through one shows through the other.
    let mut file = fs::OpenOptions::new()
        .append(true)
        .open(dir.join("b"))
        .unwrap();
    file.write_all(b"!").unwrap();
    drop(file);
    assert_eq!(fs::read(dir.join("a")).unwrap(), b"hello!");
    assert_eq!(
        fs::hard_link(dir.join("missing"), dir.join("c"))
            .unwrap_err()
            .kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn test_hard_link_on_a_simulated_disk_is_unsupported() {
    let scratch = Scratch::new("hard-link-mixed");
    let real = scratch.path().join("real");
    std::fs::write(&real, b"real").unwrap();
    let _ = on_a_simulated_disk(|dir| {
        fs::write(dir.join("a"), b"hello")?;
        let refused = fs::hard_link(dir.join("a"), dir.join("b"));
        let Err(e) = &refused else {
            return Err(io::Error::other("a hard link was made"));
        };
        expect(e.kind() == ErrorKind::Unsupported, "the kind")?;
        let text = e.to_string();
        expect(
            text.starts_with("outage: ") && text.contains("no hard links"),
            &text,
        )?;
        expect(!fs::exists(dir.join("b"))?, "no second name")?;
        // One side on the disk is enough to refuse, and nothing real changes.
        expect_kind(
            fs::hard_link(&real, dir.join("c")),
            ErrorKind::Unsupported,
            "a real file linked onto the disk",
        )?;
        expect_kind(
            fs::hard_link(dir.join("a"), real.with_extension("link")),
            ErrorKind::Unsupported,
            "a simulated file linked off the disk",
        )?;
        expect(!fs::exists(dir.join("c"))?, "no name on the disk")
    });
    assert!(!real.with_extension("link").exists());
}

#[test]
fn test_read_link_on_a_real_path_that_is_no_link_is_an_error() {
    let scratch = Scratch::new("read-link");
    let dir = scratch.path();
    fs::write(dir.join("a"), b"hello").unwrap();
    assert!(fs::read_link(dir.join("a")).is_err());
    assert_eq!(
        fs::read_link(dir.join("a")).unwrap_err().kind(),
        std::fs::read_link(dir.join("a")).unwrap_err().kind()
    );
    assert_eq!(
        fs::read_link(dir.join("missing")).unwrap_err().kind(),
        ErrorKind::NotFound
    );
}

#[test]
fn test_read_link_on_a_simulated_disk_is_invalid_input_or_not_found() {
    let _ = on_a_simulated_disk(|dir| {
        fs::create_dir(dir.join("sub"))?;
        fs::write(dir.join("a"), b"hello")?;
        expect_kind(
            fs::read_link(dir.join("a")),
            ErrorKind::InvalidInput,
            "a file",
        )?;
        expect_kind(
            fs::read_link(dir.join("sub")),
            ErrorKind::InvalidInput,
            "a directory",
        )?;
        expect_kind(fs::read_link(dir), ErrorKind::InvalidInput, "the disk")?;
        expect_kind(
            fs::read_link(dir.join("missing")),
            ErrorKind::NotFound,
            "a missing path",
        )
    });
}

// ----- times -----------------------------------------------------------------------

#[test]
fn test_times_on_a_real_path_are_what_std_answers() {
    let scratch = Scratch::new("times");
    let dir = scratch.path();
    let path = dir.join("a");
    fs::write(&path, b"hello").unwrap();
    let std_meta = std::fs::metadata(&path).unwrap();
    let by_handle = fs::File::open(&path).unwrap().metadata().unwrap();
    let by_entry = fs::read_dir(dir)
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .metadata()
        .unwrap();
    for meta in [
        fs::metadata(&path).unwrap(),
        fs::symlink_metadata(&path).unwrap(),
        by_handle,
        by_entry,
    ] {
        assert_eq!(meta.modified().unwrap(), std_meta.modified().unwrap());
        // Not every platform and file system keeps a creation time.
        assert_eq!(meta.created().ok(), std_meta.created().ok());
        assert_eq!(meta.accessed().is_ok(), std_meta.accessed().is_ok());
    }
}

#[test]
fn test_times_on_a_simulated_disk_are_unsupported() {
    let _ = on_a_simulated_disk(|dir| {
        fs::create_dir(dir.join("sub"))?;
        fs::write(dir.join("a"), b"hello")?;
        let mut metas = vec![
            fs::metadata(dir.join("a"))?,
            fs::symlink_metadata(dir.join("a"))?,
            fs::metadata(dir.join("sub"))?,
            fs::File::open(dir.join("a"))?.metadata()?,
        ];
        for entry in fs::read_dir(dir)? {
            metas.push(entry?.metadata()?);
        }
        for meta in metas {
            for (what, time) in [
                ("modified", meta.modified()),
                ("accessed", meta.accessed()),
                ("created", meta.created()),
            ] {
                match time {
                    Err(e)
                        if e.kind() == ErrorKind::Unsupported
                            && e.to_string() == "outage: a simulated disk keeps no times" => {}
                    other => return Err(io::Error::other(format!("{what}: {other:?}"))),
                }
            }
        }
        Ok(())
    });
}

#[test]
fn test_set_modified_on_a_real_file_changes_its_modified_time() {
    let scratch = Scratch::new("set-modified");
    let path = scratch.path().join("a");
    fs::write(&path, b"hello").unwrap();
    let file = fs::OpenOptions::new().write(true).open(&path).unwrap();
    assert_ne!(file.metadata().unwrap().modified().unwrap(), a_time());
    file.set_modified(a_time()).unwrap();
    assert_eq!(file.metadata().unwrap().modified().unwrap(), a_time());
    drop(file);
    assert_eq!(fs::metadata(&path).unwrap().modified().unwrap(), a_time());
    assert_eq!(
        std::fs::metadata(&path).unwrap().modified().unwrap(),
        a_time()
    );
}

#[test]
fn test_set_modified_on_a_simulated_disk_succeeds_and_records_nothing() {
    let run = |touch: bool| {
        on_a_simulated_disk(move |dir| {
            let mut file = fs::File::create(dir.join("a"))?;
            file.write_all(b"hello")?;
            if touch {
                file.set_modified(a_time())?;
                fs::File::open(dir.join("a"))?.set_modified(a_time())?;
                fs::File::open(dir)?.set_modified(a_time())?;
                expect_kind(
                    file.metadata()?.modified(),
                    ErrorKind::Unsupported,
                    "the time after it was set",
                )?;
            }
            let mut text = String::new();
            let _ = fs::File::open(dir.join("a"))?.read_to_string(&mut text)?;
            expect(text == "hello", "the bytes are untouched")
        })
    };
    let (with, without) = (run(true), run(false));
    assert_eq!(with.operations, without.operations);
    assert_eq!(with, without);
}

// ----- paths -----------------------------------------------------------------------

/// The verbatim form of a path under the simulated disk is the same path.
#[cfg(windows)]
#[test]
fn test_a_verbatim_path_is_on_the_simulated_disk() {
    let _ = on_a_simulated_disk(|dir| {
        fs::write(dir.join("a"), b"hello")?;
        let mut verbatim = std::ffi::OsString::from(r"\\?\");
        verbatim.push(dir.join("a"));
        let verbatim = PathBuf::from(verbatim);
        expect(
            fs::read(&verbatim)? == b"hello",
            "the verbatim path reads the file",
        )?;
        expect(fs::exists(&verbatim)?, "the verbatim path exists")
    });
}

/// A relative path is never on a simulated disk.
#[test]
fn test_a_relative_path_goes_to_the_real_file_system() {
    let _ = on_a_simulated_disk(|dir| {
        fs::write(dir.join("only-simulated"), b"x")?;
        expect_kind(
            fs::read("only-simulated"),
            ErrorKind::NotFound,
            "a relative path found the simulated file",
        )
    });
}

/// `..` is resolved by name and stays on the disk.
#[test]
fn test_parent_components_are_resolved_on_the_simulated_disk() {
    let _ = on_a_simulated_disk(|dir| {
        fs::create_dir(dir.join("d"))?;
        fs::write(dir.join("a"), b"hello")?;
        expect(
            fs::read(dir.join("d").join("..").join("a"))? == b"hello",
            "d/../a is a",
        )
    });
}

// ----- a cloned handle ---------------------------------------------------------------

/// Scans a log through a clone of its handle, then appends through the
/// handle itself: the append lands where the scan stopped.
fn scan_then_append(dir: &Path) -> io::Result<Vec<u8>> {
    use std::io::{BufRead, BufReader, Seek, SeekFrom};
    let path = dir.join("log");
    {
        let mut file = fs::File::create(&path)?;
        file.write_all(b"one\ntwo\n")?;
        file.sync_all()?;
    }
    let mut file = fs::OpenOptions::new().read(true).write(true).open(&path)?;
    let mut lines = 0;
    for line in BufReader::new(file.try_clone()?).lines() {
        let _ = line?;
        lines += 1;
    }
    expect(lines == 2, "two lines were scanned")?;
    file.write_all(b"three\n")?;
    // A seek through a clone moves the handle too.
    let mut clone = file.try_clone()?;
    let _ = clone.seek(SeekFrom::Start(4))?;
    expect(
        file.stream_position()? == 4,
        "the clone's seek moved the handle",
    )?;
    // A handle opened again by path has a position of its own.
    let mut other = fs::File::open(&path)?;
    expect(other.stream_position()? == 0, "a second open starts at 0")?;
    fs::read(&path)
}

/// Two threads write through clones of one handle. Each write starts where
/// the one before it ended, whichever thread made it: no record lands on
/// another.
#[test]
fn test_two_threads_writing_through_clones_do_not_write_over_each_other() {
    const RECORDS: usize = if cfg!(miri) { 8 } else { 400 };
    let _ = on_a_simulated_disk(|dir| {
        let path = dir.join("log");
        let file = fs::File::create(&path)?;
        let writers: Vec<_> = b"ab"
            .iter()
            .copied()
            .map(|who| {
                let mut clone = file.try_clone()?;
                Ok(std::thread::spawn(move || {
                    for _ in 0..RECORDS {
                        clone.write_all(&[who; 16])?;
                    }
                    io::Result::Ok(())
                }))
            })
            .collect::<io::Result<_>>()?;
        for writer in writers {
            writer
                .join()
                .map_err(|_| io::Error::other("a writer panicked"))??;
        }
        file.sync_all()?;
        let bytes = fs::read(&path)?;
        expect(bytes.len() == 2 * RECORDS * 16, "every record is there")?;
        expect(
            bytes.chunks(16).all(|r| r.iter().all(|b| *b == r[0])),
            "no record is torn by another",
        )
    });
}

#[test]
fn test_a_cloned_handle_on_a_real_path_shares_its_position() {
    let scratch = Scratch::new("clone");
    assert_eq!(
        scan_then_append(scratch.path()).unwrap(),
        b"one\ntwo\nthree\n"
    );
}

#[test]
fn test_a_cloned_handle_on_a_simulated_disk_shares_its_position() {
    let _ = on_a_simulated_disk(|dir| {
        let bytes = scan_then_append(dir)?;
        expect(
            bytes == b"one\ntwo\nthree\n",
            "the append landed after the scan",
        )
    });
}

// ----- names ---------------------------------------------------------------------------

#[test]
fn test_a_name_with_a_nul_byte_is_refused_as_std_refuses_it() {
    let scratch = Scratch::new("nul");
    let on_real = fs::File::create(scratch.path().join("a\0b")).unwrap_err();
    assert_eq!(on_real.kind(), ErrorKind::InvalidInput);
    let _ = on_a_simulated_disk(|dir| {
        expect_kind(
            fs::File::create(dir.join("a\0b")),
            ErrorKind::InvalidInput,
            "create",
        )?;
        expect_kind(
            fs::create_dir(dir.join("d\0")),
            ErrorKind::InvalidInput,
            "create_dir",
        )?;
        expect(fs::read_dir(dir)?.count() == 0, "nothing was made")
    });
}

/// A rename says what is wrong with the name, not that the two paths are
/// on different devices. And a `..` after the bad name does not make the
/// path a good one.
#[test]
fn test_a_nul_byte_in_a_rename_or_before_a_dot_dot_is_refused_as_std_refuses_it() {
    let scratch = Scratch::new("nul-rename");
    let real = scratch.path();
    std::fs::write(real.join("good"), b"x").unwrap();
    let on_real = [
        fs::rename(real.join("good"), real.join("a\0b")).unwrap_err(),
        fs::rename(real.join("a\0b"), real.join("good")).unwrap_err(),
        fs::metadata(real.join("a\0b").join("..").join("good")).unwrap_err(),
    ];
    for e in &on_real {
        assert_eq!(e.kind(), ErrorKind::InvalidInput, "{e}");
    }
    let _ = on_a_simulated_disk(|dir| {
        let (good, bad) = (dir.join("good"), dir.join("a\0b"));
        fs::write(&good, b"x")?;
        expect_kind(
            fs::rename(&good, &bad),
            ErrorKind::InvalidInput,
            "rename to the name",
        )?;
        expect_kind(
            fs::rename(&bad, &good),
            ErrorKind::InvalidInput,
            "rename from the name",
        )?;
        expect_kind(
            fs::rename(&bad, dir.join("c\0d")),
            ErrorKind::InvalidInput,
            "rename between two such names",
        )?;
        expect_kind(
            fs::metadata(bad.join("..").join("good")),
            ErrorKind::InvalidInput,
            "the name and then ..",
        )?;
        expect(fs::read(&good)? == b"x", "the file is as it was")
    });
}
