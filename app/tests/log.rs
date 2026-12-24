//! What ends up in the log while a drive is used. This has a process of its own, because there is
//! only one log in each. Needs WinFsp.
#![cfg(windows)]

#[path = "../../core/tests/support/mod.rs"]
mod support;

use hfsdrive::drive::Drive;
use hfsdrive::log;
use hfsplus::any::FileSystem;
use std::fs;
use std::path::PathBuf;
use support::*;

/// Whoever helps to find an error needs to know what was wrong, but not with which file.
#[test]
fn problems_with_files() {
    let file = std::env::temp_dir().join(format!("hfsdrive-log-{}.txt", std::process::id()));
    log::to_file(file.clone());
    let mut v = apfs::Volume::new("Privat");
    v.compressed("/Steuer 1.pdf", 98, b"x");
    v.compressed("/Steuer 2.pdf", 98, b"y");
    v.file("/Brief.txt", b"gut");
    let disk = MemDevice::new(apfs::Container::with(1000, vec![v]).disk);
    let mut drive = Drive::new(FileSystem::open_apfs(disk, 0, None).unwrap(), 512).expect("WinFsp has to be installed");
    let letter = ('D'..='Z').rev().find(|&c| drive.assign(c, false).is_ok()).expect("a free drive letter");
    let p = |name: &str| PathBuf::from(format!("{letter}:\\{name}"));
    for _ in 0..3 {
        assert!(fs::read(p("Steuer 1.pdf")).is_err() && fs::read(p("Steuer 2.pdf")).is_err());
    }
    assert_eq!(fs::read(p("Brief.txt")).unwrap(), b"gut");
    // These are normal answers.
    assert!(fs::read(p("gibt es nicht")).is_err() && fs::write(p("neu"), b"x").is_err());
    drive.eject().unwrap();
    let text = fs::read_to_string(&file).unwrap();
    fs::remove_file(&file).unwrap();
    assert_eq!(text.lines().count(), 1, "once is enough: {text}");
    assert!(text.trim_end().ends_with(" a file or folder could not be used: not supported: files compressed with method 98"), "{text}");
}
