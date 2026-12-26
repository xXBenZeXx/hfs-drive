//! Lets the user choose a file or a folder, with the window that all programs use for it.

use crate::win::{self, wide};
use crate::{dialog, t};
use std::ffi::c_void;
use std::path::PathBuf;
use std::ptr::{null, null_mut};
use std::sync::atomic::Ordering;
use windows_sys::Win32::System::Com::*;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::core::{GUID, HRESULT};

const OPEN_DIALOG: GUID = GUID::from_u128(0xd57c7288_d4ad_4768_be02_9d969532d960);

// Places of the functions in the tables of the two objects.
const RELEASE: usize = 2;
const SHOW: usize = 3;
const SET_FILE_TYPES: usize = 4;
const SET_OPTIONS: usize = 9;
const GET_OPTIONS: usize = 10;
const SET_TITLE: usize = 17;
const GET_RESULT: usize = 20;
const GET_DISPLAY_NAME: usize = 5;

type Pointer = *mut c_void;

/// An object that belongs to Windows.
struct Object(Pointer);

impl Object {
    /// One of its functions. `F` has to be the right type for it.
    unsafe fn function<F: Copy>(&self, place: usize) -> F {
        unsafe { std::mem::transmute_copy(&*(*self.0.cast::<*const usize>()).add(place)) }
    }
}

impl Drop for Object {
    fn drop(&mut self) {
        unsafe { self.function::<unsafe extern "system" fn(Pointer) -> u32>(RELEASE)(self.0) };
    }
}

fn ok(r: HRESULT) -> Option<()> {
    (r >= 0).then_some(())
}

/// `types` has names and patterns for the files that are shown. Without any, folders are chosen.
fn choose(title: &str, types: &[(String, &str)]) -> Option<PathBuf> {
    let types: Vec<[Vec<u16>; 2]> = types.iter().map(|(name, pattern)| [wide(name), wide(pattern)]).collect();
    let list: Vec<[*const u16; 2]> = types.iter().map(|t| [t[0].as_ptr(), t[1].as_ptr()]).collect();
    unsafe {
        CoInitializeEx(null(), (COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE) as u32);
        let mut window = null_mut();
        ok(CoCreateInstance(&FileOpenDialog, null_mut(), CLSCTX_INPROC_SERVER, &OPEN_DIALOG, &mut window))?;
        let window = Object(window);
        let title = wide(title);
        ok(window.function::<unsafe extern "system" fn(Pointer, *const u16) -> HRESULT>(SET_TITLE)(window.0, title.as_ptr()))?;
        let mut options = 0;
        ok(window.function::<unsafe extern "system" fn(Pointer, *mut u32) -> HRESULT>(GET_OPTIONS)(window.0, &mut options))?;
        options |= FOS_FORCEFILESYSTEM | if list.is_empty() { FOS_PICKFOLDERS } else { FOS_FILEMUSTEXIST };
        ok(window.function::<unsafe extern "system" fn(Pointer, u32) -> HRESULT>(SET_OPTIONS)(window.0, options))?;
        if !list.is_empty() {
            type SetTypes = unsafe extern "system" fn(Pointer, u32, *const [*const u16; 2]) -> HRESULT;
            ok(window.function::<SetTypes>(SET_FILE_TYPES)(window.0, list.len() as u32, list.as_ptr()))?;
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
        (t!("Disk images", "Abbilder"), "*.dmg;*.sparseimage;*.cdr;*.img;*.iso;*.dsk;*.hda"),
        (t!("All files", "Alle Dateien"), "*.*"),
    ];
    alone(|| choose(&t!("Choose a disk image", "Abbild auswählen"), &types))
}

pub fn folder() -> Option<PathBuf> {
    alone(|| choose(&t!("Choose the folder of the backup", "Ordner des Backups auswählen"), &[]))
}
