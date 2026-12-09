//! The `dm-log-writes` log reader and the replay over it, on arbitrary
//! bytes.
//!
//! A log comes from the kernel, but a run can be cut off while the log is
//! being written, and a log file can be handed to [`Log::open`] by anyone.
//! Whatever the bytes are, opening them and replaying them must end in a
//! report or an error: no panic, no endless loop, and no image larger than
//! the device the replay was given.
//!
//! ```text
//! cargo +nightly fuzz run log fuzz/seeds/log -- -max_len=16384
//! ```

#![no_main]

use std::{
    fs,
    path::PathBuf,
    sync::OnceLock,
};

use libfuzzer_sys::fuzz_target;
use outage::kernel::{Log, Replayer};

/// The device the log is replayed onto.
const DEVICE: u64 = 64 << 10;

fn dir() -> &'static PathBuf {
    static DIR: OnceLock<PathBuf> = OnceLock::new();
    DIR.get_or_init(|| {
        let dir = std::env::temp_dir().join(format!("outage-fuzz-log-{}", std::process::id()));
        fs::create_dir_all(&dir).expect("a scratch directory");
        dir
    })
}

fuzz_target!(|data: &[u8]| {
    let dir = dir();
    let path = dir.join("log.img");
    fs::write(&path, data).expect("the log file");
    let Ok(log) = Log::open(&path) else {
        return;
    };
    let mut acks = 0usize;
    for entry in log.entries() {
        // Every accessor, on whatever the header held.
        let _ = (
            entry.offset(),
            entry.len(),
            entry.is_empty(),
            entry.is_flush(),
            entry.is_fua(),
            entry.is_discard(),
            entry.is_write(),
            entry.is_cached_write(),
        );
        if entry.mark() == Some(format!("a{acks}").as_str()) {
            acks += 1;
        }
        assert_eq!(entry.len() % log.sector_size(), 0);
    }
    // The first byte of the input picks the replay's settings, so that the
    // same log is cut in more than one way.
    let pick = data.first().copied().unwrap_or(0);
    let replayer = Replayer::new(dir, DEVICE)
        .subsets(usize::from(pick & 7))
        .tears(usize::from((pick >> 3) & 3))
        .block(if pick & 32 == 0 { 0 } else { 4096 })
        .seed(u64::from(pick));
    let mut states = 0usize;
    let result = replayer.run(&log, &vec![(); acks], |image, acked| {
        states += 1;
        assert!(acked.len() <= acks);
        let len = fs::metadata(image).expect("the state's image").len();
        assert_eq!(len, DEVICE, "a state's image is not the size of the device");
        Ok(())
    });
    if let Ok(report) = result {
        assert_eq!(report.states_checked, states);
    }
    // Each entry applied by hand to an image of the device: an entry that
    // would write past its end is refused, and the image never grows.
    let applied = dir.join("applied.img");
    let image = fs::File::create(&applied).expect("an image");
    image.set_len(DEVICE).expect("the image's size");
    for entry in log.entries() {
        let _ = log.apply(&image, entry);
    }
    let len = image.metadata().expect("the image").len();
    assert_eq!(len, DEVICE, "an entry applied by hand grew the image");
    drop(image);
    for image in ["outage-base.img", "outage-state.img"] {
        if let Ok(meta) = fs::metadata(dir.join(image)) {
            assert!(meta.len() <= DEVICE, "{image} grew past the device");
        }
        let _ = fs::remove_file(dir.join(image));
    }
});
