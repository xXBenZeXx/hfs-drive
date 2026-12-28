//! Asks for the password of an encrypted drive.

use crate::dialog::{self, OPEN};
use crate::protocol::Password;
use crate::win::wide;
use crate::window::{self, BUTTON, EDIT, Look, SS_ICON, SS_NOPREFIX, STATIC, Template};
use crate::{t, text};
use std::ptr::null;
use std::sync::atomic::{AtomicUsize, Ordering};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::InvalidateRect;
use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::*;
use zeroize::{Zeroize, Zeroizing};

// Parts of the window.
const ICON: i32 = 10;
const HEADLINE: i32 = 11;
const TEXT: i32 = 12;
const INPUT: i32 = 13;
const SHOW: i32 = 14;
const MESSAGE: i32 = 15;

const WM_REJECTED: u32 = WM_APP + 1;
const WM_FINISHED: u32 = WM_APP + 2;

/// Size of the window, and where the grey part with the buttons starts. All places are in units
/// that depend on the size of the text.
const SIZE: [i16; 2] = [262, 158];
const BUTTONS: i16 = 132;
const LONGEST: usize = 255;
const DOT: usize = 0x25CF;

/// The window that is open at the moment.
static WINDOW: AtomicUsize = AtomicUsize::new(0);

struct Question<'a> {
    hint: &'a str,
    on_password: &'a dyn Fn(Password),
    look: Look,
    icons: [HICON; 2],
}

/// Shows the window. `on_password` starts the attempt, and then [`rejected`] or [`finished`] has to
/// be called. Returns as soon as the window is closed.
pub fn ask(headline: &str, about: &str, hint: &str, on_password: &dyn Fn(Password)) {
    if OPEN.swap(1, Ordering::Relaxed) != 0 {
        return;
    }
    let mut t = Template::new(text::NAME, SIZE);
    let (left, width) = (38, SIZE[0] - 48);
    t.add(STATIC, ICON, [10, 10, 21, 20], SS_ICON, "");
    t.add(STATIC, HEADLINE, [left, 9, width, 14], SS_NOPREFIX, headline);
    t.add(STATIC, TEXT, [left, 27, width, 36], SS_NOPREFIX, about);
    t.add(STATIC, -1, [left, 67, width, 9], 0, &t!("&Password:", "&Passwort:"));
    t.add(EDIT, INPUT, [left, 77, width, 14], WS_TABSTOP | (ES_PASSWORD | ES_AUTOHSCROLL) as u32, "");
    t.add(BUTTON, SHOW, [left, 95, width, 10], WS_TABSTOP | BS_AUTOCHECKBOX as u32, &t!("&Show password", "Passwort &anzeigen"));
    t.add(STATIC, MESSAGE, [left, 109, width, 18], SS_NOPREFIX, "");
    let button = |n: i16| [SIZE[0] - 10 - n * 60, BUTTONS + 6, 54, 14];
    t.add(BUTTON, IDOK, button(2), WS_TABSTOP | BS_DEFPUSHBUTTON as u32, &t!("&Open", "Ö&ffnen"));
    t.add(BUTTON, IDCANCEL, button(1), WS_TABSTOP | BS_PUSHBUTTON as u32, &t!("Cancel", "Abbrechen"));
    let icons = [false, true].map(dialog::program_icon);
    let question = Question { hint, on_password, look: Look::new(HEADLINE, MESSAGE, INPUT, BUTTONS), icons };
    t.show(Some(on_event), &raw const question as isize);
    WINDOW.store(0, Ordering::Relaxed);
    OPEN.store(0, Ordering::Relaxed);
    icons.iter().for_each(|i| _ = unsafe { DestroyIcon(*i) });
}

/// The password was wrong, so the user can try again.
pub fn rejected() {
    send(WM_REJECTED);
}

/// Closes the window.
pub fn finished() {
    send(WM_FINISHED);
}

fn send(message: u32) {
    let h = WINDOW.load(Ordering::Relaxed);
    if h != 0 {
        unsafe { SendMessageW(h as HWND, message, 0, 0) };
    }
}

/// What is written in the input field.
unsafe fn input(h: HWND) -> Zeroizing<Vec<u16>> {
    let mut text = Zeroizing::new(vec![0u16; LONGEST + 1]);
    let n = unsafe { GetDlgItemTextW(h, INPUT, text.as_mut_ptr(), text.len() as i32) };
    text[n as usize..].zeroize();
    text.truncate(n as usize);
    text
}

unsafe fn enable(h: HWND, on: bool) {
    for part in [INPUT, SHOW, IDOK] {
        unsafe { EnableWindow(GetDlgItem(h, part), on.into()) };
    }
}

unsafe extern "system" fn on_event(h: HWND, event: u32, w: WPARAM, l: LPARAM) -> isize {
    unsafe {
        let Some(q) = window::about::<Question>(h, event, l) else { return 0 };
        if let Some(r) = q.look.on_event(h, event, w, l) {
            return r;
        }
        match event {
            WM_INITDIALOG => {
                WINDOW.store(h as usize, Ordering::Relaxed);
                OPEN.store(h as usize, Ordering::Relaxed);
                SendMessageW(h, WM_SETICON, ICON_SMALL as usize, q.icons[0] as isize);
                SendDlgItemMessageW(h, ICON, STM_SETICON, q.icons[1] as usize, 0);
                SendDlgItemMessageW(h, INPUT, EM_LIMITTEXT, LONGEST, 0);
                q.look.begin(h);
                EnableWindow(GetDlgItem(h, IDOK), 0);
                SetForegroundWindow(h);
                SetFocus(GetDlgItem(h, INPUT));
                // The focus is already where it belongs.
                return 0;
            }
            WM_COMMAND => match ((w & 0xFFFF) as i32, (w >> 16) as u32) {
                (IDOK, _) => {
                    let text = input(h);
                    if !text.is_empty() {
                        enable(h, false);
                        SetFocus(GetDlgItem(h, IDCANCEL));
                        q.look.say(h, &t!("The drive is being opened …", "Das Laufwerk wird geöffnet …"), false);
                        (q.on_password)(Password::new(String::from_utf16_lossy(&text)));
                    }
                }
                (IDCANCEL, _) => return on_end(h),
                (SHOW, BN_CLICKED) => {
                    let show = IsDlgButtonChecked(h, SHOW) == BST_CHECKED;
                    SendDlgItemMessageW(h, INPUT, EM_SETPASSWORDCHAR, if show { 0 } else { DOT }, 0);
                    InvalidateRect(GetDlgItem(h, INPUT), null(), 1);
                }
                (INPUT, EN_CHANGE) => {
                    EnableWindow(GetDlgItem(h, IDOK), (GetWindowTextLengthW(GetDlgItem(h, INPUT)) > 0).into());
                }
                _ => return 0,
            },
            WM_REJECTED => {
                enable(h, true);
                let hint: String = q.hint.chars().take(100).collect();
                let wrong = t!("The password is wrong.", "Das Passwort ist falsch.");
                let hint = if hint.is_empty() { hint } else { t!(" Hint on the drive: {hint}", " Hinweis auf dem Laufwerk: {hint}") };
                q.look.say(h, &(wrong + &hint), true);
                SendDlgItemMessageW(h, INPUT, EM_SETSEL, 0, -1);
                SetFocus(GetDlgItem(h, INPUT));
                MessageBeep(MB_ICONWARNING);
            }
            WM_FINISHED => return on_end(h),
            _ => return 0,
        }
        1
    }
}

unsafe fn on_end(h: HWND) -> isize {
    unsafe {
        // Nothing may stay in the memory of the input field.
        SetDlgItemTextW(h, INPUT, wide("*".repeat(LONGEST)).as_ptr());
        EndDialog(h, 0);
    }
    1
}
