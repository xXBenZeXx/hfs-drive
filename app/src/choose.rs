//! Lets the user choose a file or a folder, with the window that all programs use for it.

use crate::win::{self, Object, Pointer, wide};
use crate::{dialog, t};
use std::path::{Path, PathBuf};
use std::ptr::{null, null_mut};
use std::sync::atomic::Ordering;
use windows_sys::Win32::System::Com::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::core::{GUID, HRESULT};

const OPEN_DIALOG: GUID = GUID::from_u128(0xd57c7288_d4ad_4768_be02_9d969532d960);
const SHELL_ITEM: GUID = GUID::from_u128(0x43826d1e_e718_42ee_bc55_a1e261c37bfe);

// Places of the functions in the tables of the two objects.
const SHOW: usize = 3;
const SET_FILE_TYPES: usize = 4;
const SET_OPTIONS: usize = 9;
const GET_OPTIONS: usize = 10;
const SET_FOLDER: usize = 12;
const SET_TITLE: usize = 17;
const SET_BUTTON: usize = 18;
const GET_RESULT: usize = 20;
const GET_DISPLAY_NAME: usize = 5;

fn ok(r: HRESULT) -> Option<()> {
    (r >= 0).then_some(())
}

#[derive(Default)]
struct Window<'a> {
    title: String,
    /// Names and patterns for the files that are shown. Without any, folders are chosen.
    types: &'a [(String, &'a str)],
    /// Other words for "Open".
    button: Option<String>,
    /// What it shows at first.
    start: Option<&'a Path>,
}

fn choose(w: Window) -> Option<PathBuf> {
    let types: Vec<[Vec<u16>; 2]> = w.types.iter().map(|(name, pattern)| [wide(name), wide(pattern)]).collect();
    let list: Vec<[*const u16; 2]> = types.iter().map(|t| [t[0].as_ptr(), t[1].as_ptr()]).collect();
    unsafe {
        CoInitializeEx(null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32);
        let mut window = null_mut();
        ok(CoCreateInstance(&FileOpenDialog, null_mut(), CLSCTX_INPROC_SERVER, &OPEN_DIALOG, &mut window))?;
        let window = Object(window);
        let title = wide(w.title);
        ok(window.function::<unsafe extern "system" fn(Pointer, *const u16) -> HRESULT>(SET_TITLE)(window.0, title.as_ptr()))?;
        let mut options = 0;
        ok(window.function::<unsafe extern "system" fn(Pointer, *mut u32) -> HRESULT>(GET_OPTIONS)(window.0, &mut options))?;
        options |= FOS_FORCEFILESYSTEM | if list.is_empty() { FOS_PICKFOLDERS } else { FOS_FILEMUSTEXIST };
        ok(window.function::<unsafe extern "system" fn(Pointer, u32) -> HRESULT>(SET_OPTIONS)(window.0, options))?;
        if !list.is_empty() {
            type SetTypes = unsafe extern "system" fn(Pointer, u32, *const [*const u16; 2]) -> HRESULT;
            ok(window.function::<SetTypes>(SET_FILE_TYPES)(window.0, list.len() as u32, list.as_ptr()))?;
        }
        if let Some(button) = w.button.map(wide) {
            ok(window.function::<unsafe extern "system" fn(Pointer, *const u16) -> HRESULT>(SET_BUTTON)(window.0, button.as_ptr()))?;
        }
        if let Some(start) = w.start.map(wide) {
            let mut item = null_mut();
            ok(SHCreateItemFromParsingName(start.as_ptr(), null_mut(), &SHELL_ITEM, &mut item))?;
            let item = Object(item);
            ok(window.function::<unsafe extern "system" fn(Pointer, Pointer) -> HRESULT>(SET_FOLDER)(window.0, item.0))?;
        }
        // Fails if the user does not choose anything.
        ok(window.function::<unsafe extern "system" fn(Pointer, Pointer) -> HRESULT>(SHOW)(window.0, null_mut()))?;
        let mut item = null_mut();
        ok(window.function::<unsafe extern "system" fn(Pointer, *mut Pointer) -> HRESULT>(GET_RESULT)(window.0, &mut item))?;
        let item = Object(item);
        let mut path = null_mut();
        type GetName = unsafe extern "system" fn(Pointer, SIGDN, *mut *mut u16) -> HRESULT;
        ok(item.function::<GetName>(GET_DISPLAY_NAME)(item.0, SIGDN_FILESYSPATH, &mut path))?;
        let result = win::path(win::chars(path));
        CoTaskMemFree(path.cast());
        Some(result)
    }
}

/// Like the other windows, this one is the only one at a time.
fn alone(f: impl FnOnce() -> Option<PathBuf>) -> Option<PathBuf> {
    if dialog::OPEN.swap(1, Ordering::Relaxed) != 0 {
        return None;
    }
    let result = f();
    dialog::OPEN.store(0, Ordering::Relaxed);
    result
}

pub fn image() -> Option<PathBuf> {
    let types = [
        (t!("Disk images", "Abbilder"), "*.dmg;*.sparseimage;*.cdr;*.img;*.iso;*.dsk;*.hda;*.image;*.dc42"),
        (t!("All files", "Alle Dateien"), "*.*"),
    ];
    let title = t!("Choose a disk image", "Abbild auswählen");
    alone(|| choose(Window { title, types: &types, ..Window::default() }))
}

pub fn folder() -> Option<PathBuf> {
    let title = t!("Choose the folder of the backup", "Ordner des Backups auswählen");
    alone(|| choose(Window { title, ..Window::default() }))
}

/// A folder on a certain drive.
pub fn folder_on(root: &Path, title: &str) -> Option<PathBuf> {
    alone(|| choose(Window { title: title.into(), start: Some(root), ..Window::default() }))
}

/// A folder for copies.
pub fn target(title: &str) -> Option<PathBuf> {
    let button = Some(t!("Copy here", "Hier sichern"));
    alone(|| choose(Window { title: title.into(), button, ..Window::default() }))
}
