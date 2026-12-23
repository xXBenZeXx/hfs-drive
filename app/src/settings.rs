//! What the program remembers about each volume: its last drive letter and whether writing
//! is allowed.

use crate::win;
use windows_sys::Win32::System::Registry::{HKEY, HKEY_LOCAL_MACHINE};

#[derive(Clone)]
pub struct Settings {
    root: usize,
    key: String,
}

impl Settings {
    pub fn new(root: HKEY, key: &str) -> Settings {
        Settings { root: root as usize, key: key.into() }
    }
    /// Only administrators and the service can change these.
    pub fn of_this_computer() -> Settings {
        Settings::new(HKEY_LOCAL_MACHINE, "SOFTWARE\\HFS Drive\\Volumes")
    }
    fn get(&self, volume: &str, name: &str) -> Option<u32> {
        win::registry_number(self.root as HKEY, &format!("{}\\{volume}", self.key), name)
    }
    fn set(&self, volume: &str, name: &str, value: u32) {
        let key = format!("{}\\{volume}", self.key);
        if self.get(volume, name) == Some(value) {
            return;
        }
        if let Err(e) = win::set_registry_number(self.root as HKEY, &key, name, value) {
            crate::log!("a setting could not be saved: {e}");
        }
    }

    pub fn letter(&self, volume: &str) -> Option<char> {
        self.get(volume, "Letter").and_then(char::from_u32).filter(|c| ('D'..='Z').contains(c))
    }
    pub fn set_letter(&self, volume: &str, letter: char) {
        self.set(volume, "Letter", letter as u32);
    }
    pub fn write(&self, volume: &str) -> bool {
        self.get(volume, "Write") == Some(1)
    }
    pub fn set_write(&self, volume: &str, on: bool) {
        self.set(volume, "Write", on as u32);
    }
}
