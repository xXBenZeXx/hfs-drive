//! Small helpers around the Windows API.

// Registry keys look like pointers to the checker, but they are only handles.
#![allow(clippy::not_unsafe_ptr_arg_deref)]

use std::ffi::{OsStr, OsString, c_void};
use std::io;
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::ptr::{null, null_mut};
use std::time::Duration;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Globalization::{CSTR_EQUAL, CompareStringOrdinal};
use windows_sys::Win32::System::Registry::*;
use windows_sys::Win32::System::SystemInformation::GetSystemTimeAsFileTime;
use windows_sys::Win32::System::Time::*;
use windows_sys::Win32::System::WindowsProgramming::{QueryInterruptTime, QueryUnbiasedInterruptTime};
use windows_sys::core::{GUID, HRESULT};

/// Text with a zero at the end, as Windows expects it.
pub fn wide(s: impl AsRef<OsStr>) -> Vec<u16> {
    s.as_ref().encode_wide().chain([0]).collect()
}

/// What a date in local time means, both in steps of 100 nanoseconds since 1601. Whether it was summer or
/// winter then makes a difference.
pub fn utc_of_local(local: u64) -> u64 {
    let from = FILETIME { dwLowDateTime: local as u32, dwHighDateTime: (local >> 32) as u32 };
    let mut to = from;
    let done = unsafe {
        let (mut wall, mut utc) = std::mem::zeroed();
        FileTimeToSystemTime(&from, &mut wall) != 0
            && TzSpecificLocalTimeToSystemTime(null(), &wall, &mut utc) != 0
            && SystemTimeToFileTime(&utc, &mut to) != 0
    };
    if done { u64::from(to.dwHighDateTime) << 32 | u64::from(to.dwLowDateTime) } else { local }
}

/// Seconds between the time at this place and that in Greenwich.
pub fn time_zone() -> i32 {
    // Any moment will do, but it has to be summer or winter as it is now.
    let (mut now, mut asked) = (FILETIME { dwLowDateTime: 0, dwHighDateTime: 0 }, 0);
    unsafe { GetSystemTimeAsFileTime(&mut now) };
    let now = u64::from(now.dwHighDateTime) << 32 | u64::from(now.dwLowDateTime);
    for _ in 0..2 {
        // The first answer is about an hour that may still be in the other half of the year.
        asked = now as i64 - utc_of_local((now as i64 + asked) as u64) as i64 + asked;
    }
    (asked / 10_000_000) as i32
}

/// The bytes of a number like {E75CAF8F-…} in the order in which people write it. On disk, some of them are the other way round.
pub fn guid_bytes(b: [u8; 16]) -> [u8; 16] {
    const ORDER: [usize; 16] = [3, 2, 1, 0, 5, 4, 7, 6, 8, 9, 10, 11, 12, 13, 14, 15];
    ORDER.map(|i| b[i])
}

/// Text up to the first zero.
pub fn text(b: &[u16]) -> String {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    String::from_utf16_lossy(&b[..end])
}

/// Whether two names are the same for Windows, which only disregards upper and lower case.
pub fn same_name(a: &[u16], b: &[u16]) -> bool {
    a.len() == b.len()
        && unsafe { CompareStringOrdinal(a.as_ptr(), a.len() as i32, b.as_ptr(), b.len() as i32, 1) } == CSTR_EQUAL
}

/// The characters of a zero-terminated string.
///
/// # Safety
/// `p` must point to a zero-terminated string that stays valid while the result is used.
pub unsafe fn chars<'a>(p: *const u16) -> &'a [u16] {
    if p.is_null() {
        return &[];
    }
    let mut n = 0;
    unsafe {
        while *p.add(n) != 0 {
            n += 1;
        }
        std::slice::from_raw_parts(p, n)
    }
}

pub fn path(b: &[u16]) -> std::path::PathBuf {
    let end = b.iter().position(|&c| c == 0).unwrap_or(b.len());
    OsString::from_wide(&b[..end]).into()
}

/// How long the computer has slept since it was started, at least and at most.
pub fn time_asleep() -> (Duration, Duration) {
    // One of these clocks stops while the computer sleeps. They cannot be read at the same moment.
    let (mut before, mut all, mut after) = (0, 0, 0);
    unsafe {
        QueryUnbiasedInterruptTime(&mut before);
        QueryInterruptTime(&mut all);
        QueryUnbiasedInterruptTime(&mut after);
    }
    let without = |awake: u64| Duration::from_nanos(all.saturating_sub(awake).saturating_mul(100));
    (without(after), without(before))
}

/// Closes a Windows handle when it is no longer needed.
#[derive(Debug)]
pub struct Owned(pub HANDLE);

unsafe impl Send for Owned {}
unsafe impl Sync for Owned {}

impl Owned {
    /// Takes the result of a function that returns an invalid handle on failure.
    pub fn check(h: HANDLE) -> io::Result<Owned> {
        if h == INVALID_HANDLE_VALUE || h.is_null() { Err(io::Error::last_os_error()) } else { Ok(Owned(h)) }
    }
}

impl Drop for Owned {
    fn drop(&mut self) {
        unsafe { CloseHandle(self.0) };
    }
}

/// Turns the result of a function that returns 0 on failure into a proper result.
pub fn ok(r: BOOL) -> io::Result<()> {
    if r == 0 { Err(io::Error::last_os_error()) } else { Ok(()) }
}

/// The same for functions that return a number below 0 on failure.
pub fn check(r: HRESULT) -> io::Result<()> {
    if r < 0 { Err(io::Error::from_raw_os_error(r)) } else { Ok(()) }
}

pub type Pointer = *mut c_void;

/// An object that belongs to Windows. It starts with a pointer to a table of its functions.
pub struct Object(pub Pointer);

impl Object {
    /// One of its functions.
    ///
    /// # Safety
    /// The object must have so many functions, and `F` has to be the right type for this one.
    pub unsafe fn function<F: Copy>(&self, place: usize) -> F {
        unsafe { std::mem::transmute_copy(&*(*self.0.cast::<*const usize>()).add(place)) }
    }
    /// The same object, but with another table of functions.
    pub fn with(&self, interface: &GUID) -> io::Result<Object> {
        type Query = unsafe extern "system" fn(Pointer, *const GUID, *mut Pointer) -> HRESULT;
        let mut other = null_mut();
        check(unsafe { self.function::<Query>(0)(self.0, interface, &mut other) })?;
        Ok(Object(other))
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        unsafe { self.function::<unsafe extern "system" fn(Pointer) -> u32>(2)(self.0) };
    }
}

/// Reads a text from the registry.
pub fn registry_text(root: HKEY, key: &str, name: &str) -> Option<String> {
    let mut buf = vec![0u16; 1024];
    let mut size = (buf.len() * 2) as u32;
    let r = unsafe {
        RegGetValueW(
            root,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr().cast::<c_void>(),
            &mut size,
        )
    };
    (r == ERROR_SUCCESS).then(|| text(&buf))
}

/// Reads a number from the registry.
pub fn registry_number(root: HKEY, key: &str, name: &str) -> Option<u32> {
    let mut value = 0u32;
    let mut size = 4;
    let r = unsafe {
        RegGetValueW(
            root,
            wide(key).as_ptr(),
            wide(name).as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            (&raw mut value).cast::<c_void>(),
            &mut size,
        )
    };
    (r == ERROR_SUCCESS).then_some(value)
}

/// Writes a number to the registry and creates the key if necessary.
pub fn set_registry_number(root: HKEY, key: &str, name: &str, value: u32) -> io::Result<()> {
    set_registry(root, key, name, REG_OPTION_NON_VOLATILE, REG_DWORD, &value.to_le_bytes())
}

/// Writes a text to the registry. If the key does not exist yet, Windows forgets it as soon as the user signs out. That is
/// also true for all keys that lead to it, and nobody can put anything lasting into them. So these should be there before.
pub fn set_registry_text_for_now(root: HKEY, key: &str, name: &str, value: &str) -> io::Result<()> {
    let value: Vec<u8> = wide(value).into_iter().flat_map(u16::to_le_bytes).collect();
    set_registry(root, key, name, REG_OPTION_VOLATILE, REG_SZ, &value)
}

/// Creates a key if it is not there yet.
pub fn create_registry_key(root: HKEY, key: &str) -> io::Result<()> {
    open_or_create(root, key, REG_OPTION_NON_VOLATILE).map(|h| _ = unsafe { RegCloseKey(h) })
}

/// Deletes a key and everything in it. It does not have to be there.
pub fn delete_registry_key(root: HKEY, key: &str) -> io::Result<()> {
    match unsafe { RegDeleteTreeW(root, wide(key).as_ptr()) } {
        ERROR_SUCCESS | ERROR_FILE_NOT_FOUND | ERROR_PATH_NOT_FOUND => Ok(()),
        r => Err(io::Error::from_raw_os_error(r as i32)),
    }
}

/// Deletes a key if there are no others in it.
pub fn delete_last_registry_key(root: HKEY, key: &str) {
    unsafe { RegDeleteKeyW(root, wide(key).as_ptr()) };
}

/// The option is only for a new key, and for all new keys that lead to it.
fn open_or_create(root: HKEY, key: &str, option: u32) -> io::Result<HKEY> {
    let mut h: HKEY = null_mut();
    match unsafe { RegCreateKeyExW(root, wide(key).as_ptr(), 0, null(), option, KEY_SET_VALUE, null(), &mut h, null_mut()) } {
        ERROR_SUCCESS => Ok(h),
        r => Err(io::Error::from_raw_os_error(r as i32)),
    }
}

fn set_registry(root: HKEY, key: &str, name: &str, option: u32, kind: u32, value: &[u8]) -> io::Result<()> {
    let h = open_or_create(root, key, option)?;
    unsafe {
        let r = RegSetValueExW(h, wide(name).as_ptr(), 0, kind, value.as_ptr(), value.len() as u32);
        RegCloseKey(h);
        if r == ERROR_SUCCESS { Ok(()) } else { Err(io::Error::from_raw_os_error(r as i32)) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows_sys::Win32::System::SystemInformation::GetTickCount64;

    #[test]
    fn dates_in_local_time() {
        let local_of_utc = |utc: u64| unsafe {
            let from = FILETIME { dwLowDateTime: utc as u32, dwHighDateTime: (utc >> 32) as u32 };
            let (mut a, mut b) = (std::mem::zeroed(), std::mem::zeroed());
            let mut to = from;
            assert!(FileTimeToSystemTime(&from, &mut a) != 0 && SystemTimeToTzSpecificLocalTime(null(), &a, &mut b) != 0);
            assert!(SystemTimeToFileTime(&b, &mut to) != 0);
            u64::from(to.dwHighDateTime) << 32 | u64::from(to.dwLowDateTime)
        };
        // A winter day and a summer day in 1994, at noon.
        for seconds in [12_403_800_000u64, 12_419_438_400] {
            let utc = seconds * 10_000_000;
            assert_eq!(utc_of_local(local_of_utc(utc)), utc);
        }
        // Nobody knows what this means, so it stays.
        assert_eq!(utc_of_local(u64::MAX), u64::MAX);
    }

    #[test]
    fn nobody_sleeps_during_this_test() {
        let (_, before) = time_asleep();
        std::thread::sleep(Duration::from_millis(100));
        let (least, most) = time_asleep();
        assert!(least <= before && before <= most + Duration::from_secs(1), "{before:?}, now {least:?} to {most:?}");
        assert!(least <= most && most < Duration::from_millis(unsafe { GetTickCount64() }));
    }
}
