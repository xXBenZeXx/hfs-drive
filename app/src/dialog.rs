//! Questions and messages in the look of Windows.

use crate::update::Memory;
use crate::win::{chars, wide};
use crate::{t, text};
use std::os::windows::process::CommandExt;
use std::path::Path;
use std::process::Command;
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicUsize, Ordering};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Shell::ShellExecuteW;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// The user closed the dialog without choosing anything.
pub const NOTHING: i32 = 2;
/// The user clicked on the link to the page about this program.
pub const ABOUT: i32 = 3;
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
                "log" => open(&crate::service::log_file().to_string_lossy()),
                web => open(web),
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

    /// Shows the dialog and returns the number of the choice, [`NOTHING`] or [`ABOUT`].
    pub fn show(&self) -> i32 {
        if OPEN.swap(1, Ordering::Relaxed) != 0 {
            return NOTHING;
        }
        self.show_at(&OPEN)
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
        let mut flags = TDF_ENABLE_HYPERLINKS | TDF_ALLOW_DIALOG_CANCELLATION | TDF_SIZE_TO_CONTENT;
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
            nDefaultButton: 0,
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
            c if c >= OPEN_IMAGE => c,
            _ => NOTHING,
        }
    }
}
