//! Asks for the password of an encrypted drive. The dialogs Windows offers have no place for one,
//! so this window is built here, in the same look.

use crate::dialog::{self, OPEN};
use crate::protocol::Password;
use crate::win::wide;
use crate::{t, text};
use std::cell::Cell;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicUsize, Ordering};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Diagnostics::Debug::MessageBeep;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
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
const WM_NEW_FONT: u32 = WM_APP + 3;

// Kinds of controls and styles that are missing in the Windows library for Rust.
const BUTTON: u16 = 0x80;
const EDIT: u16 = 0x81;
const STATIC: u16 = 0x82;
const SS_ICON: u32 = 0x3;
const SS_NOPREFIX: u32 = 0x80;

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
    /// The message says that something went wrong.
    wrong: Cell<bool>,
    font: Cell<HFONT>,
    icons: [HICON; 2],
}

/// A window in the form Windows expects in memory.
struct Template(Vec<u16>);

impl Template {
    fn long(&mut self, v: u32) {
        self.0.extend([v as u16, (v >> 16) as u16]);
    }
    fn text(&mut self, t: &str) {
        self.0.extend(wide(t));
    }
    fn new(title: &str) -> Template {
        let mut t = Template(vec![1, 0xFFFF]);
        t.long(0);
        t.long(0);
        t.long(WS_POPUP | WS_CAPTION | WS_SYSMENU | (DS_SETFONT | DS_MODALFRAME | DS_CENTER) as u32);
        // Number of controls, place, size, no menu and no class of its own.
        t.0.extend([0, 0, 0, SIZE[0] as u16, SIZE[1] as u16, 0, 0]);
        t.text(title);
        // Size and weight of the font, not italic, any character set.
        t.0.extend([9, 400, 0x100]);
        t.text("Segoe UI");
        t
    }
    fn add(&mut self, class: u16, id: i32, place: [i16; 4], style: u32, text: &str) {
        self.0.resize(self.0.len().next_multiple_of(2), 0);
        self.long(0);
        self.long(if class == EDIT { WS_EX_CLIENTEDGE } else { 0 });
        self.long(WS_CHILD | WS_VISIBLE | style);
        self.0.extend(place.map(|v| v as u16));
        self.long(id as u32);
        self.0.extend([0xFFFF, class]);
        self.text(text);
        self.0.push(0);
        self.0[8] += 1;
    }
}

/// Shows the window. `on_password` starts the attempt, and then [`rejected`] or [`finished`] has to
/// be called. Returns as soon as the window is closed.
pub fn ask(headline: &str, about: &str, hint: &str, on_password: &dyn Fn(Password)) {
    if OPEN.swap(1, Ordering::Relaxed) != 0 {
        return;
    }
    let mut t = Template::new(text::NAME);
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
    // Windows wants it at an address that can be divided by four.
    let aligned: Vec<u32> = t.0.chunks(2).map(|c| u32::from(c[0]) | c.get(1).map_or(0, |&h| u32::from(h) << 16)).collect();
    let icons = [false, true].map(dialog::program_icon);
    let question = Question { hint, on_password, wrong: Cell::new(false), font: Cell::new(null_mut()), icons };
    let r = unsafe {
        DialogBoxIndirectParamW(null_mut(), aligned.as_ptr().cast(), null_mut(), Some(on_event), &raw const question as isize)
    };
    WINDOW.store(0, Ordering::Relaxed);
    OPEN.store(0, Ordering::Relaxed);
    unsafe {
        DeleteObject(question.font.get());
        DestroyIcon(icons[0]);
        DestroyIcon(icons[1]);
    }
    if r == -1 {
        crate::log!("the window for the password could not be shown: {}", std::io::Error::last_os_error());
    }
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

unsafe fn message(h: HWND, q: &Question, text: &str, wrong: bool) {
    q.wrong.set(wrong);
    unsafe {
        SetDlgItemTextW(h, MESSAGE, wide(text).as_ptr());
        InvalidateRect(GetDlgItem(h, MESSAGE), null(), 1);
    }
}

unsafe fn enable(h: HWND, on: bool) {
    for part in [INPUT, SHOW, IDOK] {
        unsafe { EnableWindow(GetDlgItem(h, part), on.into()) };
    }
}

unsafe extern "system" fn on_event(h: HWND, event: u32, w: WPARAM, l: LPARAM) -> isize {
    // Behind the result of the last message and the address of this function.
    const QUESTION: WINDOW_LONG_PTR_INDEX = 16;
    unsafe {
        if event == WM_INITDIALOG {
            SetWindowLongPtrW(h, QUESTION, l);
        }
        let Some(q) = (GetWindowLongPtrW(h, QUESTION) as *const Question).as_ref() else { return 0 };
        match event {
            WM_INITDIALOG => {
                WINDOW.store(h as usize, Ordering::Relaxed);
                OPEN.store(h as usize, Ordering::Relaxed);
                SendMessageW(h, WM_SETICON, ICON_SMALL as usize, q.icons[0] as isize);
                SendDlgItemMessageW(h, ICON, STM_SETICON, q.icons[1] as usize, 0);
                SendDlgItemMessageW(h, INPUT, EM_LIMITTEXT, LONGEST, 0);
                SendMessageW(h, WM_NEW_FONT, 0, 0);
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
                        message(h, q, &t!("The drive is being opened …", "Das Laufwerk wird geöffnet …"), false);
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
                message(h, q, &(wrong + &hint), true);
                SendDlgItemMessageW(h, INPUT, EM_SETSEL, 0, -1);
                SetFocus(GetDlgItem(h, INPUT));
                MessageBeep(MB_ICONWARNING);
            }
            WM_FINISHED => return on_end(h),
            // Another screen can have another size of text. Windows only takes care of the rest.
            WM_DPICHANGED => {
                PostMessageW(h, WM_NEW_FONT, 0, 0);
                return 0;
            }
            WM_NEW_FONT => {
                let height = -(GetDpiForWindow(h) as i32) * 12 / 72;
                let font = CreateFontW(height, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET as u32, 0, 0, CLEARTYPE_QUALITY as u32, 0, wide("Segoe UI").as_ptr());
                SendDlgItemMessageW(h, HEADLINE, WM_SETFONT, font as usize, 1);
                DeleteObject(q.font.replace(font));
            }
            WM_CTLCOLORDLG => return GetSysColorBrush(COLOR_WINDOW) as isize,
            WM_CTLCOLORSTATIC => {
                let (dc, id) = (w as HDC, GetDlgCtrlID(l as HWND));
                // People who need other colours have set them in Windows.
                let usual = GetSysColor(COLOR_WINDOW) == 0xFF_FFFF;
                SetTextColor(dc, match id {
                    HEADLINE if usual => 0x99_3300,
                    MESSAGE if usual && q.wrong.get() => 0x1C_2BC4,
                    INPUT => GetSysColor(COLOR_GRAYTEXT),
                    _ => GetSysColor(COLOR_WINDOWTEXT),
                });
                SetBkColor(dc, GetSysColor(COLOR_WINDOW));
                return GetSysColorBrush(COLOR_WINDOW) as isize;
            }
            WM_ERASEBKGND => {
                let (dc, mut area, mut buttons) = (w as HDC, RECT { left: 0, top: 0, right: 0, bottom: 0 }, RECT { left: 0, top: 0, right: 0, bottom: BUTTONS.into() });
                GetClientRect(h, &mut area);
                MapDialogRect(h, &mut buttons);
                let top = buttons.bottom;
                FillRect(dc, &RECT { bottom: top, ..area }, GetSysColorBrush(COLOR_WINDOW));
                FillRect(dc, &RECT { top, bottom: top + 1, ..area }, GetSysColorBrush(COLOR_3DLIGHT));
                FillRect(dc, &RECT { top: top + 1, ..area }, GetSysColorBrush(COLOR_3DFACE));
                SetWindowLongPtrW(h, DWLP_MSGRESULT as i32, 1);
            }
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
