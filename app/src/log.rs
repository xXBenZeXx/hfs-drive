//! A small log file, so that problems on other people's computers can be understood.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::Mutex;

/// Beyond this size the log starts over. The previous one is kept.
const MAX_SIZE: u64 = 512 * 1024;

static FILE: Mutex<Option<PathBuf>> = Mutex::new(None);

/// The log of programs without administrator rights. They cannot write next to the program.
pub fn file_of_user() -> PathBuf {
    PathBuf::from(std::env::var_os("LOCALAPPDATA").unwrap_or_default()).join("HFS Drive").join("log.txt")
}

/// Writes to this file from now on instead of the console.
pub fn to_file(path: PathBuf) {
    *FILE.lock().unwrap_or_else(|e| e.into_inner()) = Some(path);
}

/// Unexpected errors in the program end up in the log as well.
pub fn catch_panics() {
    std::panic::set_hook(Box::new(|info| write(&format!("unexpected error: {info}"))));
}

/// The same for crashes, which should not happen. Without this they would leave no trace.
pub fn catch_crashes() {
    use windows_sys::Win32::System::Diagnostics::Debug::{EXCEPTION_POINTERS, AddVectoredExceptionHandler};
    unsafe extern "system" fn handler(e: *mut EXCEPTION_POINTERS) -> i32 {
        // Invalid memory access, division by zero, stack overflow, damaged memory. Others are
        // part of the normal life of a program.
        const SERIOUS: [u32; 6] = [0xC000_0005, 0xC000_001D, 0xC000_0094, 0xC000_00FD, 0xC000_0374, 0xC000_0409];
        let (code, address) = unsafe {
            let r = &*(*e).ExceptionRecord;
            (r.ExceptionCode as u32, r.ExceptionAddress)
        };
        if !SERIOUS.contains(&code) {
            return 0;
        }
        write(&format!("crash {code:#x} at {address:?}\n{}", std::backtrace::Backtrace::force_capture()));
        0
    }
    unsafe { AddVectoredExceptionHandler(1, Some(handler)) };
}

/// Date and time, as they are in front of every line.
pub fn now() -> String {
    use windows_sys::Win32::System::SystemInformation::GetLocalTime;
    let mut t = unsafe { std::mem::zeroed() };
    unsafe { GetLocalTime(&mut t) };
    format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", t.wYear, t.wMonth, t.wDay, t.wHour, t.wMinute, t.wSecond)
}

fn open(path: &PathBuf) -> std::io::Result<File> {
    if std::fs::metadata(path).is_ok_and(|m| m.len() > MAX_SIZE) {
        let _ = std::fs::rename(path, path.with_extension("old.txt"));
    }
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    OpenOptions::new().create(true).append(true).open(path)
}

pub fn write(message: &str) {
    let file = FILE.lock().unwrap_or_else(|e| e.into_inner());
    match &*file {
        Some(path) => {
            if let Ok(mut f) = open(path) {
                let _ = writeln!(f, "{} {message}", now());
            }
        }
        None => eprintln!("{message}"),
    }
}

#[macro_export]
macro_rules! log {
    ($($arg:tt)*) => { $crate::log::write(&format!($($arg)*)) };
}
