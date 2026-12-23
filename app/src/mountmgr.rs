//! The mount manager, the part of Windows that hands out drive letters.

use crate::win::{self, Owned, ok, wide};
use std::io;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::time::Duration;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Storage::FileSystem::*;
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Registry::*;

const QUERY_AUTO_MOUNT: u32 = 0x6d << 16 | 15 << 2;
const SET_AUTO_MOUNT: u32 = 0x6d << 16 | (FILE_READ_DATA | FILE_WRITE_DATA) << 14 | 16 << 2;

/// Where this program notes that Windows has to hand out letters again.
const KEY: &str = "SOFTWARE\\HFS Drive";
const NOTE: &str = "LettersOff";

fn open(access: u32) -> io::Result<Owned> {
    let (name, share) = (wide("\\\\.\\MountPointManager"), FILE_SHARE_READ | FILE_SHARE_WRITE);
    unsafe { Owned::check(CreateFileW(name.as_ptr(), access, share, null(), OPEN_EXISTING, 0, null_mut())) }
}

/// Whether Windows gives a letter to every new drive.
pub fn hands_out_letters() -> io::Result<bool> {
    let (h, mut on, mut n) = (open(0)?, 0u32, 0);
    ok(unsafe { DeviceIoControl(h.0, QUERY_AUTO_MOUNT, null(), 0, (&raw mut on).cast(), 4, &mut n, null_mut()) })?;
    Ok(on != 0)
}

fn hand_out_letters() -> io::Result<()> {
    let (h, on, mut n) = (open(GENERIC_READ | GENERIC_WRITE)?, 1u32, 0);
    ok(unsafe { DeviceIoControl(h.0, SET_AUTO_MOUNT, (&raw const on).cast(), 4, null_mut(), 0, &mut n, null_mut()) })
}

fn note(off: bool) {
    if let Err(e) = win::set_registry_number(HKEY_LOCAL_MACHINE, KEY, NOTE, off as u32) {
        crate::log!("a note about the drive letters could not be saved: {e}");
    }
}

fn make_up() {
    match hands_out_letters() {
        Ok(true) => note(false),
        // The note stays if it does not work, for the next start.
        _ => match hand_out_letters() {
            Ok(()) => note(false),
            Err(e) => crate::log!("Windows no longer hands out drive letters: {e}"),
        },
    }
}

/// Runs `assign`, which gives one of our drives a letter, and makes sure that Windows still hands
/// out letters afterwards.
///
/// WinFsp switches that off for a moment, so that Windows does not choose a letter of its own. It
/// does not expect two of these at the same time, and it leaves everything switched off if
/// something fails. New hard disks would then no longer get a letter, even after a restart.
pub fn assign<T>(assign: impl FnOnce() -> T) -> T {
    static ONE_AT_A_TIME: Mutex<()> = Mutex::new(());
    let _turn = ONE_AT_A_TIME.lock().unwrap_or_else(|e| e.into_inner());
    // If it is off, another program with WinFsp may be in the middle of this right now.
    let on = (0..4).any(|n| {
        std::thread::sleep(Duration::from_millis(n * 50));
        matches!(hands_out_letters(), Ok(true))
    });
    if !on {
        return assign();
    }
    // In case this program is stopped halfway.
    note(true);
    let r = assign();
    make_up();
    r
}

/// Puts things right if the program was stopped while a drive got its letter.
pub fn repair() {
    if win::registry_number(HKEY_LOCAL_MACHINE, KEY, NOTE) == Some(1) {
        make_up();
    }
}

/// Letters that Windows keeps for other drives, for example for a USB stick that is not plugged
/// in right now. Windows forgets about it when another drive gets the letter.
pub fn reserved_letters() -> u32 {
    let mut key: HKEY = null_mut();
    let mut letters = 0;
    unsafe {
        let path = wide("SYSTEM\\MountedDevices");
        if RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_QUERY_VALUE, &mut key) != ERROR_SUCCESS {
            return 0;
        }
        for i in 0.. {
            let (mut name, mut len, mut size) = ([0u16; 256], 256, 0);
            match RegEnumValueW(key, i, name.as_mut_ptr(), &mut len, null(), null_mut(), null_mut(), &mut size) {
                ERROR_SUCCESS => letters |= reserved(&win::text(&name), size),
                // Longer than any name with a letter.
                ERROR_MORE_DATA => {}
                _ => break,
            }
        }
        RegCloseKey(key);
    }
    letters
}

/// The letter of an entry, as a bit. `size` is the length of what identifies the drive.
fn reserved(name: &str, size: u32) -> u32 {
    /// This is how long it is for drives of WinFsp, which are never the same twice.
    const WINFSP: u32 = 16;
    match name.strip_prefix("\\DosDevices\\").map(str::as_bytes) {
        Some([letter @ b'A'..=b'Z', b':']) if size != WINFSP => 1 << (letter - b'A'),
        _ => 0,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn letters_of_other_drives_are_recognised() {
        assert_eq!(reserved("\\DosDevices\\A:", 12), 1);
        assert_eq!(reserved("\\DosDevices\\E:", 180), 1 << 4);
        assert_eq!(reserved("\\DosDevices\\E:", 16), 0);
        assert_eq!(reserved("\\??\\Volume{01234567-89ab-11f1-b3de-010101010000}", 180), 0);
        assert_eq!(reserved("#{01234567-89ab-11f1-b3de-010101010000}", 180), 0);
        assert_eq!(reserved("\\DosDevices\\", 12), 0);
    }

    #[test]
    fn windows_can_be_asked() {
        hands_out_letters().unwrap();
        // The drive Windows itself is on always has an entry.
        assert_ne!(reserved_letters(), 0);
    }
}
