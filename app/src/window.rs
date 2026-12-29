//! Windows with places to type something. The dialogs that Windows offers have none, so these are built here, in the same look.

use crate::win::wide;
use std::cell::Cell;
use std::ptr::null_mut;
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::UI::Controls::{UDS_ALIGNRIGHT, UDS_ARROWKEYS, UDS_AUTOBUDDY, UDS_NOTHOUSANDS, UDS_SETBUDDYINT};
use windows_sys::Win32::UI::HiDpi::GetDpiForWindow;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WM_NEW_FONT: u32 = WM_APP + 100;

// Kinds of controls and styles that are missing in the Windows library for Rust.
pub const BUTTON: u16 = 0x80;
pub const EDIT: u16 = 0x81;
pub const STATIC: u16 = 0x82;
pub const COMBOBOX: u16 = 0x85;
pub const SS_RIGHT: u32 = 0x2;
pub const SS_ICON: u32 = 0x3;
pub const SS_OWNERDRAW: u32 = 0xD;
pub const SS_NOPREFIX: u32 = 0x80;

/// A window in the form Windows expects in memory. All places are in units that depend on the size of the text.
pub struct Template(Vec<u16>);

impl Template {
    fn long(&mut self, v: u32) {
        self.0.extend([v as u16, (v >> 16) as u16]);
    }
    fn text(&mut self, t: &str) {
        self.0.extend(wide(t));
    }
    pub fn new(title: &str, size: [i16; 2]) -> Template {
        Template::with(WS_POPUP | WS_CAPTION | WS_SYSMENU | (DS_MODALFRAME | DS_CENTER) as u32, 0, title, size)
    }
    /// Something with a scroll bar that is a part of another window. With the tab key, people get into it and out of it again.
    pub fn inside(size: [i16; 2]) -> Template {
        Template::with(WS_CHILD | WS_VISIBLE | WS_VSCROLL | DS_CONTROL as u32, WS_EX_CONTROLPARENT, "", size)
    }
    fn with(style: u32, more: u32, title: &str, size: [i16; 2]) -> Template {
        let mut t = Template(vec![1, 0xFFFF]);
        t.long(0);
        t.long(more);
        t.long(style | DS_SETFONT as u32);
        // Number of controls, place, size, no menu and no class of its own.
        t.0.extend([0, 0, 0, size[0] as u16, size[1] as u16, 0, 0]);
        t.text(title);
        // Size and weight of the font, not italic, any character set.
        t.0.extend([9, 400, 0x100]);
        t.text("Segoe UI");
        t
    }
    pub fn add(&mut self, class: u16, id: i32, place: [i16; 4], style: u32, text: &str) {
        self.add_as(&[0xFFFF, class], id, place, style, text);
    }
    /// Two arrows for the number in the input field that was added before them. They go to its right end.
    pub fn add_arrows(&mut self, id: i32) {
        let style = UDS_AUTOBUDDY | UDS_SETBUDDYINT | UDS_ALIGNRIGHT | UDS_ARROWKEYS | UDS_NOTHOUSANDS;
        self.add_as(&wide("msctls_updown32"), id, [0; 4], style, "");
    }
    fn add_as(&mut self, class: &[u16], id: i32, place: [i16; 4], style: u32, text: &str) {
        self.0.resize(self.0.len().next_multiple_of(2), 0);
        self.long(0);
        self.long(if class == [0xFFFF, EDIT] { WS_EX_CLIENTEDGE } else { 0 });
        self.long(WS_CHILD | WS_VISIBLE | style);
        self.0.extend(place.map(|v| v as u16));
        self.long(id as u32);
        self.0.extend(class);
        self.text(text);
        self.0.push(0);
        self.0[8] += 1;
    }
    /// Windows wants it at an address that can be divided by four.
    fn aligned(&self) -> Vec<u32> {
        self.0.chunks(2).map(|c| u32::from(c[0]) | c.get(1).map_or(0, |&h| u32::from(h) << 16)).collect()
    }
    /// Shows the window until it is closed. `about` gets to `on_event` with the first message.
    pub fn show(&self, on_event: DLGPROC, about: isize) -> isize {
        let r = unsafe { DialogBoxIndirectParamW(null_mut(), self.aligned().as_ptr().cast(), null_mut(), on_event, about) };
        if r == -1 {
            crate::log!("a window could not be shown: {}", std::io::Error::last_os_error());
        }
        r
    }
    /// Puts something from [`Template::inside`] into a window.
    ///
    /// # Safety
    /// `h` has to be a window of this thread.
    pub unsafe fn put_into(&self, h: HWND, on_event: DLGPROC, about: isize) -> HWND {
        let inside = unsafe { CreateDialogIndirectParamW(null_mut(), self.aligned().as_ptr().cast(), h, on_event, about) };
        if inside.is_null() {
            crate::log!("a part of a window could not be made: {}", std::io::Error::last_os_error());
        }
        inside
    }
}

/// Turns units of a window into pixels.
///
/// # Safety
/// `h` has to be a window that was made from a [`Template`].
pub unsafe fn pixels(h: HWND, x: i16, y: i16) -> [i32; 2] {
    let mut r = RECT { left: x.into(), top: y.into(), right: 0, bottom: 0 };
    unsafe { MapDialogRect(h, &mut r) };
    [r.left, r.top]
}

/// What such a window looks like: a blue headline, and a grey part with the buttons.
pub struct Look {
    pub headline: i32,
    /// Something that is wrong is written here in red.
    pub message: i32,
    pub wrong: Cell<bool>,
    /// An input field that shows that nothing can be typed right now.
    pub input: i32,
    /// Where the grey part starts.
    pub buttons: Cell<i16>,
    font: Cell<HFONT>,
}

impl Drop for Look {
    fn drop(&mut self) {
        unsafe { DeleteObject(self.font.get()) };
    }
}

impl Look {
    pub fn new(headline: i32, message: i32, input: i32, buttons: i16) -> Look {
        Look { headline, message, wrong: Cell::new(false), input, buttons: Cell::new(buttons), font: Cell::new(null_mut()) }
    }

    /// Has to be called once the window exists.
    ///
    /// # Safety
    /// `h` has to be the window.
    pub unsafe fn begin(&self, h: HWND) {
        unsafe { SendMessageW(h, WM_NEW_FONT, 0, 0) };
    }

    /// # Safety
    /// `h` has to be the window.
    pub unsafe fn say(&self, h: HWND, text: &str, wrong: bool) {
        self.wrong.set(wrong);
        unsafe {
            SetDlgItemTextW(h, self.message, wide(text).as_ptr());
            InvalidateRect(GetDlgItem(h, self.message), std::ptr::null(), 1);
        }
    }

    /// Takes care of all messages about colours and sizes. Nothing if it is about something else.
    ///
    /// # Safety
    /// The message has to come from Windows.
    pub unsafe fn on_event(&self, h: HWND, event: u32, w: WPARAM, l: LPARAM) -> Option<isize> {
        unsafe {
            match event {
                // Another screen can have another size of text. Windows only takes care of the rest.
                WM_DPICHANGED => {
                    PostMessageW(h, WM_NEW_FONT, 0, 0);
                    return Some(0);
                }
                WM_NEW_FONT => {
                    let height = -(GetDpiForWindow(h) as i32) * 12 / 72;
                    let font = CreateFontW(height, 0, 0, 0, 400, 0, 0, 0, DEFAULT_CHARSET as u32, 0, 0, CLEARTYPE_QUALITY as u32, 0, wide("Segoe UI").as_ptr());
                    SendDlgItemMessageW(h, self.headline, WM_SETFONT, font as usize, 1);
                    DeleteObject(self.font.replace(font));
                }
                WM_CTLCOLORDLG => return Some(GetSysColorBrush(COLOR_WINDOW) as isize),
                WM_CTLCOLORSTATIC => {
                    let (dc, id) = (w as HDC, GetDlgCtrlID(l as HWND));
                    // People who need other colours have set them in Windows.
                    let usual = GetSysColor(COLOR_WINDOW) == 0xFF_FFFF;
                    SetTextColor(dc, match id {
                        id if id == self.headline && usual => 0x99_3300,
                        id if id == self.message && usual && self.wrong.get() => 0x1C_2BC4,
                        id if id == self.input => GetSysColor(COLOR_GRAYTEXT),
                        _ => GetSysColor(COLOR_WINDOWTEXT),
                    });
                    SetBkColor(dc, GetSysColor(COLOR_WINDOW));
                    return Some(GetSysColorBrush(COLOR_WINDOW) as isize);
                }
                WM_ERASEBKGND => {
                    let nothing = RECT { left: 0, top: 0, right: 0, bottom: 0 };
                    let (dc, mut area, mut buttons) = (w as HDC, nothing, RECT { bottom: self.buttons.get().into(), ..nothing });
                    GetClientRect(h, &mut area);
                    MapDialogRect(h, &mut buttons);
                    let top = buttons.bottom;
                    FillRect(dc, &RECT { bottom: top, ..area }, GetSysColorBrush(COLOR_WINDOW));
                    FillRect(dc, &RECT { top, bottom: top + 1, ..area }, GetSysColorBrush(COLOR_3DLIGHT));
                    FillRect(dc, &RECT { top: top + 1, ..area }, GetSysColorBrush(COLOR_3DFACE));
                    SetWindowLongPtrW(h, DWLP_MSGRESULT as i32, 1);
                }
                _ => return None,
            }
            Some(1)
        }
    }
}

/// Puts what belongs to a window next to it, and finds it again for every later message.
///
/// # Safety
/// The first message has to come with a pointer to a `T` that exists for as long as the window.
pub unsafe fn about<'a, T>(h: HWND, event: u32, l: LPARAM) -> Option<&'a T> {
    // Behind the result of the last message and the address of the function for messages.
    const ABOUT: WINDOW_LONG_PTR_INDEX = 16;
    unsafe {
        if event == WM_INITDIALOG {
            SetWindowLongPtrW(h, ABOUT, l);
        }
        (GetWindowLongPtrW(h, ABOUT) as *const T).as_ref()
    }
}
