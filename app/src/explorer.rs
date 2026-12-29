//! The command "Eject" that the Explorer shows for a drive. Windows only has one of its own for drives that it can read itself.
//!
//! It is only there for the letters of Mac drives, so it changes together with them. That is why this program makes it, and
//! not the setup. It also has the language of the user this way.

use crate::{t, win};
use std::io;
use windows_sys::Win32::System::Registry::HKEY_CURRENT_USER;

/// Commands that only the current user has.
pub const COMMANDS: &str = "Software\\Classes\\Drive\\shell";
const NAME: &str = "HFSDrive.Eject";

/// For which drives the Explorer shows it.
fn applies_to(letters: &[char]) -> String {
    letters.iter().map(|l| format!("System.ItemPathDisplay:=\"{l}:\\\"")).collect::<Vec<_>>().join(" OR ")
}

/// Shows the command for these drives, and for no others.
pub fn show_eject(commands: &str, letters: &[char]) -> io::Result<()> {
    let key = format!("{commands}\\{NAME}");
    if letters.is_empty() {
        return win::delete_registry_key(HKEY_CURRENT_USER, &key);
    }
    let program = std::env::current_exe()?;
    let set = |key: &str, name: &str, value: &str| win::set_registry_text_for_now(HKEY_CURRENT_USER, key, name, value);
    // This has to be the first one. Without it, every drive would have the command.
    set(&key, "AppliesTo", &applies_to(letters))?;
    set(&key, "MUIVerb", &t!("Eject", "Auswerfen"))?;
    set(&key, "Icon", &format!("{},0", program.display()))?;
    // The Explorer puts in "E:\". In quotation marks, the last sign would change what the second one means.
    set(&format!("{key}\\command"), "", &format!("\"{}\" {} %1", program.display(), crate::tray::EJECT))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_for_mac_drives() {
        assert_eq!(applies_to(&['E']), r#"System.ItemPathDisplay:="E:\""#);
        assert_eq!(applies_to(&['E', 'Z']), r#"System.ItemPathDisplay:="E:\" OR System.ItemPathDisplay:="Z:\""#);
    }

    #[test]
    fn it_comes_and_goes_with_the_drives() {
        let commands = format!("Software\\HFS Drive Test {} explorer", std::process::id());
        let key = format!("{commands}\\{NAME}");
        let get = |key: &str, name: &str| win::registry_text(HKEY_CURRENT_USER, key, name);
        show_eject(&commands, &[]).unwrap();
        show_eject(&commands, &['E', 'Z']).unwrap();
        assert_eq!(get(&key, "AppliesTo"), Some(applies_to(&['E', 'Z'])));
        assert!(get(&key, "MUIVerb").is_some() && get(&key, "Icon").is_some_and(|i| i.ends_with(".exe,0")));
        assert!(get(&format!("{key}\\command"), "").is_some_and(|c| c.starts_with('"') && c.ends_with(".exe\" --eject %1")));
        show_eject(&commands, &['E']).unwrap();
        assert_eq!(get(&key, "AppliesTo"), Some(applies_to(&['E'])));
        show_eject(&commands, &[]).unwrap();
        assert_eq!((get(&key, "AppliesTo"), get(&format!("{key}\\command"), "")), (None, None));
        win::delete_registry_key(HKEY_CURRENT_USER, &commands).unwrap();
    }
}
