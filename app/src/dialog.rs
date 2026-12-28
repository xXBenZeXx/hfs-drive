//! Questions and messages in the look of Windows.

use crate::update::Memory;
use crate::win::{chars, wide};
use crate::{t, text};
use std::cell::{Cell, RefCell};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// The user closed the dialog without choosing anything.
pub const NOTHING: i32 = 2;
/// The user clicked on the link to the page about this program.
pub const ABOUT: i32 = 3;
/// The user wants to erase a drive and set it up for a Mac.
pub const SETUP: i32 = 97;
/// The user wants to open a disk image or a backup.
pub const OPEN_IMAGE: i32 = 98;
/// The user wants to have a report about an error.
pub const REPORT: i32 = 99;
/// First number that can be used for other choices.
pub const CHOICE: i32 = 100;

#[derive(Default)]
pub struct Dialog {
    pub headline: String,
    pub text: String,
    /// Number, name and explanation of everything the user can choose.
    pub choices: Vec<(i32, String, String)>,
    pub warning: bool,
    pub footer: String,
    /// There is nothing left that could be cancelled.
    pub is_over: bool,
    /// The choices cannot be undone, so Enter cancels.
    pub careful: bool,
    /// Shows the switch for looking for new versions, and whether it is on.
    pub look_for_updates: Option<bool>,
}

/// The dialog that is open at the moment. There is never more than one.
pub(crate) static OPEN: AtomicUsize = AtomicUsize::new(0);
/// Except for the windows about copying a drive, which can take hours.
pub(crate) static BESIDE: AtomicUsize = AtomicUsize::new(0);

/// What a dialog has to know while it is open.
struct Link {
    /// A link that was clicked takes the place of a choice.
    chosen: i32,
    /// Where the window belongs.
    place: &'static AtomicUsize,
}

/// Puts the open dialog in front of everything else.
pub fn is_open() -> bool {
    let h = OPEN.load(Ordering::Relaxed);
    if h > 1 {
        unsafe { SetForegroundWindow(h as HWND) };
    }
    h != 0
}

pub fn program_icon(large: bool) -> HICON {
    let mut icon = null_mut();
    let size = if large { LIM_LARGE } else { LIM_SMALL };
    unsafe { LoadIconMetric(GetModuleHandleW(null()), 1 as *const u16, size, &mut icon) };
    icon
}

pub fn open(target: &str) {
    unsafe { ShellExecuteW(null_mut(), null(), wide(target).as_ptr(), null(), null(), SW_SHOWNORMAL) };
}

/// Shows a file in the Explorer, so that it can be passed on from there.
pub fn show_file(file: &Path) {
    let _ = Command::new("explorer.exe").raw_arg(format!("/select,\"{}\"", file.display())).spawn();
}

unsafe extern "system" fn on_event(h: HWND, event: i32, _: WPARAM, l: LPARAM, link: isize) -> i32 {
    let link = link as *mut Link;
    let follow = |to: i32| unsafe {
        (*link).chosen = to;
        PostMessageW(h, TDM_CLICK_BUTTON as u32, NOTHING as usize, 0);
    };
    match event {
        TDN_CREATED => unsafe {
            (*link).place.store(h as usize, Ordering::Relaxed);
            SetForegroundWindow(h);
        },
        TDN_HYPERLINK_CLICKED => {
            let target = String::from_utf16_lossy(unsafe { chars(l as *const u16) });
            match target.as_str() {
                "about" => follow(ABOUT),
                "open" => follow(OPEN_IMAGE),
                "setup" => follow(SETUP),
                "log" => open(&crate::service::log_file().to_string_lossy()),
                // Names of drives can look like links.
                web if web.starts_with("https://") => open(web),
                _ => {}
            }
        }
        _ => {}
    }
    0
}

impl Dialog {
    /// Adds the offer to save a report about an error.
    pub fn with_report(mut self) -> Dialog {
        self.choices.push((
            REPORT,
            t!("Save a report about an error", "Fehlerbericht speichern"),
            t!("A text file that can be passed on. Without passwords and names of files.", "Eine Textdatei zum Weitergeben, ohne Passwörter und Dateinamen."),
        ));
        self
    }

    /// Adds the offer to open a disk image.
    pub fn with_open_image(mut self) -> Dialog {
        self.choices.push((
            OPEN_IMAGE,
            t!("Open a disk image or a backup", "Abbild oder Backup öffnen"),
            t!("A .dmg file, or a Time Machine backup on a NAS.", "Eine .dmg-Datei oder ein Time-Machine-Backup auf einem NAS."),
        ));
        self
    }

    /// Adds the offer to erase a drive and set it up for a Mac.
    pub fn with_setup(mut self) -> Dialog {
        self.choices.push((
            SETUP,
            t!("Format a drive for Mac", "Laufwerk für den Mac formatieren"),
            t!("Deletes everything on a USB drive or an SD card and sets it up again.", "Löscht alles auf einem USB-Laufwerk oder einer SD-Karte und richtet es neu ein."),
        ));
        self
    }

    /// Shows the dialog and returns the number of the choice, [`NOTHING`] or [`ABOUT`].
    pub fn show(&self) -> i32 {
        if OPEN.swap(1, Ordering::Relaxed) != 0 {
            return NOTHING;
        }
        self.show_at(&OPEN)
    }

    /// The same for a window with a place of its own, also if another dialog is open.
    pub(crate) fn show_in(&self, place: &'static AtomicUsize) -> i32 {
        self.show_at(place)
    }

    /// The same, also if another dialog is open.
    pub fn show_beside(&self) -> i32 {
        self.show_at(&BESIDE)
    }

    fn show_at(&self, place: &'static AtomicUsize) -> i32 {
        // An ampersand would underline the next letter.
        let choices: Vec<(i32, Vec<u16>)> = self
            .choices
            .iter()
            .map(|(id, name, note)| (*id, wide(format!("{name}\n{note}").trim_end().replace('&', "&&"))))
            .collect();
        let buttons: Vec<TASKDIALOG_BUTTON> =
            choices.iter().map(|(id, t)| TASKDIALOG_BUTTON { nButtonID: *id, pszButtonText: t.as_ptr() }).collect();
        let [title, headline, text, footer] =
            [text::NAME, &self.headline, &self.text, &self.footer].map(|t| if t.is_empty() { vec![] } else { wide(t) });
        let switch = self.look_for_updates.map_or(vec![], |_| {
            wide(t!("Look for new versions at github.com", "Bei github.com nach neuen Versionen suchen"))
        });
        let pointer = |t: &Vec<u16>| if t.is_empty() { null() } else { t.as_ptr() };
        let mut flags = TDF_ALLOW_DIALOG_CANCELLATION | TDF_SIZE_TO_CONTENT;
        // Every dialog with links has some at the bottom. In all others, names of drives must not turn into links.
        if !footer.is_empty() {
            flags |= TDF_ENABLE_HYPERLINKS;
        }
        if !buttons.is_empty() {
            flags |= TDF_USE_COMMAND_LINKS;
        }
        if self.look_for_updates == Some(true) {
            flags |= TDF_VERIFICATION_FLAG_CHECKED;
        }
        let icon = if self.warning {
            TASKDIALOGCONFIG_0 { pszMainIcon: TD_WARNING_ICON }
        } else {
            flags |= TDF_USE_HICON_MAIN;
            TASKDIALOGCONFIG_0 { hMainIcon: program_icon(true) }
        };
        let (mut chosen, mut link, mut ticked) = (NOTHING, Link { chosen: NOTHING, place }, 0);
        let config = TASKDIALOGCONFIG {
            cbSize: size_of::<TASKDIALOGCONFIG>() as u32,
            hwndParent: null_mut(),
            hInstance: null_mut(),
            dwFlags: flags,
            dwCommonButtons: if self.is_over || self.choices.iter().all(|c| c.0 < CHOICE) { TDCBF_CLOSE_BUTTON } else { TDCBF_CANCEL_BUTTON },
            pszWindowTitle: pointer(&title),
            Anonymous1: icon,
            pszMainInstruction: pointer(&headline),
            pszContent: pointer(&text),
            cButtons: buttons.len() as u32,
            pButtons: if buttons.is_empty() { null() } else { buttons.as_ptr() },
            nDefaultButton: if self.careful { NOTHING } else { 0 },
            cRadioButtons: 0,
            pRadioButtons: null(),
            nDefaultRadioButton: 0,
            pszVerificationText: pointer(&switch),
            pszExpandedInformation: null(),
            pszExpandedControlText: null(),
            pszCollapsedControlText: null(),
            Anonymous2: TASKDIALOGCONFIG_1 { pszFooterIcon: null() },
            pszFooter: pointer(&footer),
            pfCallback: Some(on_event),
            lpCallbackData: &raw mut link as isize,
            cxWidth: 0,
        };
        let r = unsafe { TaskDialogIndirect(&config, &mut chosen, null_mut(), &mut ticked) };
        place.store(0, Ordering::Relaxed);
        if r < 0 {
            crate::log!("a dialog could not be shown: {r:#x}");
        } else if self.look_for_updates.is_some_and(|on| on != (ticked != 0)) {
            Memory::of_user().switch(ticked != 0);
        }
        match chosen {
            _ if link.chosen != NOTHING => link.chosen,
            c if c >= SETUP => c,
            _ => NOTHING,
        }
    }
}

// ---- something that takes a while ----

/// Puts a window in front that may be hidden behind others.
pub(crate) fn show_again(place: &AtomicUsize) {
    let h = place.load(Ordering::Relaxed) as HWND;
    if !h.is_null() {
        unsafe {
            ShowWindow(h, SW_RESTORE);
            SetForegroundWindow(h);
        }
    }
}

/// Something that somebody is waiting for.
pub(crate) trait Work {
    fn is_finished(&self) -> bool;
    fn stop(&self);
    /// How much of it is done, from 0 to 1. Nothing as long as nobody knows it.
    fn part(&self) -> Option<f64>;
    fn text(&self) -> String;
}

/// Work that somebody else does and counts.
pub(crate) struct Counted {
    done: AtomicU64,
    all: AtomicU64,
    is_unwanted: AtomicBool,
    is_finished: AtomicBool,
    text: Mutex<String>,
}

impl Counted {
    pub fn new(text: String) -> Counted {
        let (done, all, is_unwanted, is_finished) = Default::default();
        Counted { done, all, is_unwanted, is_finished, text: Mutex::new(text) }
    }
    /// Something else is going on now.
    pub fn say(&self, text: String) {
        *self.text.lock().unwrap_or_else(|e| e.into_inner()) = text;
    }
    pub fn has_begun(&self) -> bool {
        self.done.load(Ordering::Relaxed) > 0
    }
    /// As long as nobody knows how much there is, the second number is 0.
    pub fn set(&self, done: u64, all: u64) {
        self.done.store(done, Ordering::Relaxed);
        self.all.store(all, Ordering::Relaxed);
    }
    pub fn finish(&self) {
        self.is_finished.store(true, Ordering::Relaxed);
    }
    pub fn has_finished(&self) -> bool {
        self.is_finished.load(Ordering::Relaxed)
    }
    /// The user has stopped it.
    pub fn is_unwanted(&self) -> bool {
        self.is_unwanted.load(Ordering::Relaxed)
    }
}

impl Work for Counted {
    fn is_finished(&self) -> bool {
        self.has_finished()
    }
    fn stop(&self) {
        self.is_unwanted.store(true, Ordering::Relaxed);
    }
    fn part(&self) -> Option<f64> {
        let (done, all) = (self.done.load(Ordering::Relaxed), self.all.load(Ordering::Relaxed));
        (all > 0).then(|| done as f64 / all as f64)
    }
    fn text(&self) -> String {
        if self.is_unwanted() { t!("Stopping …", "Wird angehalten …") } else { self.text.lock().unwrap_or_else(|e| e.into_inner()).clone() }
    }
}

/// What the window about it has to know.
struct Waiting<'a> {
    work: &'a dyn Work,
    place: &'static AtomicUsize,
    /// The work has ended, so the window may close.
    is_closing: Cell<bool>,
    /// The bar shows how much is done, and not only that something happens.
    is_counted: Cell<bool>,
    text: RefCell<String>,
}

const STOP: i32 = CHOICE;

/// Shows how far something is, until it has ended. The user can stop it.
pub(crate) fn show_work(headline: &str, footer: &str, work: &dyn Work, place: &'static AtomicUsize) {
    let (is_closing, is_counted, first) = (Cell::new(false), Cell::new(false), work.text());
    let [title, headline, content, footer, stop] = [text::NAME, headline, &first, footer, &t!("Stop", "Anhalten")].map(wide);
    let waiting = Waiting { work, place, is_closing, is_counted, text: RefCell::new(first) };
    let button = TASKDIALOG_BUTTON { nButtonID: STOP, pszButtonText: stop.as_ptr() };
    let mut config: TASKDIALOGCONFIG = unsafe { std::mem::zeroed() };
    config.cbSize = size_of::<TASKDIALOGCONFIG>() as u32;
    config.dwFlags = TDF_ALLOW_DIALOG_CANCELLATION | TDF_CAN_BE_MINIMIZED | TDF_CALLBACK_TIMER | TDF_SHOW_MARQUEE_PROGRESS_BAR | TDF_USE_HICON_MAIN;
    config.pszWindowTitle = title.as_ptr();
    config.Anonymous1 = TASKDIALOGCONFIG_0 { hMainIcon: program_icon(true) };
    config.pszMainInstruction = headline.as_ptr();
    config.pszContent = content.as_ptr();
    config.pszFooter = footer.as_ptr();
    config.cButtons = 1;
    config.pButtons = &button;
    config.pfCallback = Some(on_news);
    config.lpCallbackData = &raw const waiting as isize;
    config.cxWidth = 270;
    let r = unsafe { TaskDialogIndirect(&config, null_mut(), null_mut(), null_mut()) };
    place.store(0, Ordering::Relaxed);
    if r < 0 {
        // The work goes on without a window.
        crate::log!("the window for the progress could not be shown: {r:#x}");
    }
}

unsafe extern "system" fn on_news(h: HWND, event: i32, _: WPARAM, _: LPARAM, waiting: isize) -> i32 {
    let waiting = unsafe { &*(waiting as *const Waiting) };
    let send = |message: i32, w: usize, l: isize| unsafe { SendMessageW(h, message as u32, w, l) };
    match event {
        TDN_CREATED => {
            waiting.place.store(h as usize, Ordering::Relaxed);
            send(TDM_SET_PROGRESS_BAR_MARQUEE, 1, 0);
            for (size, large) in [(ICON_SMALL, false), (ICON_BIG, true)] {
                send(WM_SETICON as i32, size as usize, program_icon(large) as isize);
            }
            unsafe { SetForegroundWindow(h) };
        }
        TDN_BUTTON_CLICKED if waiting.is_closing.get() => {}
        // Also the cross in the corner. What is going on right now has to come to an end first.
        TDN_BUTTON_CLICKED => {
            waiting.work.stop();
            send(TDM_ENABLE_BUTTON, STOP as usize, 0);
            return S_FALSE;
        }
        TDN_TIMER if waiting.work.is_finished() => {
            waiting.is_closing.set(true);
            unsafe { PostMessageW(h, TDM_CLICK_BUTTON as u32, IDCANCEL as usize, 0) };
        }
        TDN_TIMER => {
            let text = waiting.work.text();
            if *waiting.text.borrow() != text {
                send(TDM_SET_ELEMENT_TEXT, TDE_CONTENT as usize, wide(&text).as_ptr() as isize);
                waiting.text.replace(text);
            }
            let Some(part) = waiting.work.part() else { return S_OK };
            if !waiting.is_counted.replace(true) {
                send(TDM_SET_PROGRESS_BAR_MARQUEE, 0, 0);
                send(TDM_SET_MARQUEE_PROGRESS_BAR, 0, 0);
                send(TDM_SET_PROGRESS_BAR_RANGE, 0, 1000 << 16);
            }
            let part = (part.clamp(0.0, 1.0) * 1000.0) as usize;
            send(TDM_SET_PROGRESS_BAR_POS, part, 0);
            // This is what the taskbar shows.
            unsafe { SetWindowTextW(h, wide(format!("{} % {}", part / 10, text::NAME)).as_ptr()) };
        }
        _ => {}
    }
    S_OK
}
