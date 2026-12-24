//! Gets rid of administrator rights that this program should not have.
//!
//! A setup or a console that runs as administrator passes its rights on. Windows then keeps the
//! drives of this program apart from those of the Explorer, so nobody would see the disk images it
//! opens. The Explorer could not pass any files on to it either.

use crate::win::{self, Owned, wide};
use std::ffi::{OsStr, OsString};
use std::io;
use std::ptr::{null, null_mut};
use windows_sys::Win32::Foundation::HANDLE;
use windows_sys::Win32::Security::*;
use windows_sys::Win32::System::Threading::*;
use windows_sys::Win32::UI::WindowsAndMessaging::{GetShellWindow, GetWindowThreadProcessId};

fn token(process: HANDLE, access: TOKEN_ACCESS_MASK) -> io::Result<Owned> {
    let mut token = null_mut();
    win::ok(unsafe { OpenProcessToken(process, access, &mut token) })?;
    Owned::check(token)
}

fn is_elevated(token: &Owned) -> io::Result<bool> {
    let (mut elevation, mut size) = (TOKEN_ELEVATION { TokenIsElevated: 0 }, 0);
    let place = (&raw mut elevation).cast();
    win::ok(unsafe { GetTokenInformation(token.0, TokenElevation, place, size_of::<TOKEN_ELEVATION>() as u32, &mut size) })?;
    Ok(elevation.TokenIsElevated != 0)
}

/// The command line that leads to the same arguments again.
fn command_line(program: &OsStr, args: &[OsString]) -> Vec<u16> {
    let mut line = OsString::new();
    for part in std::iter::once(program).chain(args.iter().map(OsString::as_os_str)) {
        line.push("\"");
        line.push(part);
        // A single backslash at the end would hide the quotation mark.
        line.push(if part.as_encoded_bytes().ends_with(b"\\") { "\\\" " } else { "\" " });
    }
    wide(line)
}

/// Starts this program again with the rights of the desktop, if it has more than that. Returns
/// whether this one can end now.
pub fn hand_over(args: &[OsString]) -> io::Result<bool> {
    if !is_elevated(&token(unsafe { GetCurrentProcess() }, TOKEN_QUERY)?)? {
        return Ok(false);
    }
    unsafe {
        let mut id = 0;
        GetWindowThreadProcessId(GetShellWindow(), &mut id);
        if id == 0 {
            // Installed from afar, without anybody who could see it.
            return Ok(true);
        }
        let desktop = Owned::check(OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, 0, id))?;
        let desktop = token(desktop.0, TOKEN_QUERY | TOKEN_DUPLICATE)?;
        if is_elevated(&desktop)? {
            // On some computers, everything runs as administrator.
            return Ok(false);
        }
        let access = TOKEN_QUERY | TOKEN_DUPLICATE | TOKEN_ASSIGN_PRIMARY | TOKEN_ADJUST_DEFAULT | TOKEN_ADJUST_SESSIONID;
        let mut own = null_mut();
        win::ok(DuplicateTokenEx(desktop.0, access, null(), SecurityImpersonation, TokenPrimary, &mut own))?;
        let own = Owned::check(own)?;
        let program = std::env::current_exe()?;
        let mut line = command_line(program.as_os_str(), args);
        let start = STARTUPINFOW { cb: size_of::<STARTUPINFOW>() as u32, ..std::mem::zeroed() };
        let mut new: PROCESS_INFORMATION = std::mem::zeroed();
        win::ok(CreateProcessWithTokenW(own.0, 0, wide(&program).as_ptr(), line.as_mut_ptr(), 0, null(), null(), &start, &mut new))?;
        drop((Owned(new.hProcess), Owned(new.hThread)));
    }
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn arguments_survive() {
        let line = |args: &[&str]| {
            let args: Vec<OsString> = args.iter().map(OsString::from).collect();
            win::text(&command_line(OsStr::new("C:\\Program Files\\a.exe"), &args))
        };
        assert_eq!(line(&["--background"]), "\"C:\\Program Files\\a.exe\" \"--background\" ");
        assert_eq!(line(&["E:\\Mein Urlaub.dmg"]), "\"C:\\Program Files\\a.exe\" \"E:\\Mein Urlaub.dmg\" ");
        assert_eq!(line(&["E:\\"]), "\"C:\\Program Files\\a.exe\" \"E:\\\\\" ");
        assert_eq!(line(&[]), "\"C:\\Program Files\\a.exe\" ");
    }
}
