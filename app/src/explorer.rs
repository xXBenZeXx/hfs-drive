//! What the Explorer shows for Mac drives: a symbol of their own, and the command "Eject". Windows only has such a command for
//! drives that it can read itself.
//!
//! Both are only there for the letters of Mac drives, so they change together with them. That is why this program makes them,
//! and not the setup. The command also has the language of the user this way.

use crate::{t, win};
use std::io;
use windows_sys::Win32::System::Registry::HKEY_CURRENT_USER;

/// Where Windows looks for both. Only the current user has it.
pub const CLASSES: &str = "Software\\Classes";
const COMMANDS: &str = "Drive\\shell";
const EJECT: &str = "HFSDrive.Eject";
const SYMBOLS: &str = "Applications\\Explorer.exe\\Drives";
/// The number of the symbol in this program. Its own one is number 1.
const SYMBOL: &str = "-2";

/// Shows both for these drives, and for no others.
pub fn show(classes: &str, letters: &[char]) -> io::Result<()> {
    show_symbols(&format!("{classes}\\{SYMBOLS}"), letters).and(show_eject(&format!("{classes}\\{COMMANDS}"), letters))
}

fn set(key: &str, name: &str, value: &str) -> io::Result<()> {
    win::set_registry_text_for_now(HKEY_CURRENT_USER, key, name, value)
}

/// Whether a symbol comes from this program, maybe from a copy in another place.
fn is_ours(symbol: &str) -> bool {
    let (file, number) = symbol.rsplit_once(',').unwrap_or_default();
    number == SYMBOL && file.rsplit('\\').next().is_some_and(|name| name.to_lowercase().starts_with("hfsdrive"))
}

fn show_symbols(symbols: &str, letters: &[char]) -> io::Result<()> {
    let ours = format!("{},{SYMBOL}", std::env::current_exe()?.display());
    for letter in 'A'..='Z' {
        let drive = format!("{symbols}\\{letter}");
        let key = format!("{drive}\\DefaultIcon");
        let now = win::registry_text(HKEY_CURRENT_USER, &key, "");
        match (now, letters.contains(&letter)) {
            // Somebody has chosen another one for this letter.
            (Some(now), _) if !is_ours(&now) => {}
            (Some(now), true) if now == ours => {}
            (_, true) => {
                win::create_registry_key(HKEY_CURRENT_USER, symbols)?;
                set(&key, "", &ours)?;
            }
            (Some(_), false) => {
                win::delete_registry_key(HKEY_CURRENT_USER, &key)?;
                win::delete_last_registry_key(HKEY_CURRENT_USER, &drive);
            }
            (None, false) => {}
        }
    }
    Ok(())
}

/// For which drives the Explorer shows the command.
fn applies_to(letters: &[char]) -> String {
    letters.iter().map(|l| format!("System.ItemPathDisplay:=\"{l}:\\\"")).collect::<Vec<_>>().join(" OR ")
}

fn show_eject(commands: &str, letters: &[char]) -> io::Result<()> {
    let key = format!("{commands}\\{EJECT}");
    if letters.is_empty() {
        return win::delete_registry_key(HKEY_CURRENT_USER, &key);
    }
    let program = std::env::current_exe()?;
    win::create_registry_key(HKEY_CURRENT_USER, commands)?;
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

    fn get(key: &str, name: &str) -> Option<String> {
        win::registry_text(HKEY_CURRENT_USER, key, name)
    }

    #[test]
    fn only_for_mac_drives() {
        assert_eq!(applies_to(&['E']), r#"System.ItemPathDisplay:="E:\""#);
        assert_eq!(applies_to(&['E', 'Z']), r#"System.ItemPathDisplay:="E:\" OR System.ItemPathDisplay:="Z:\""#);
        assert!(is_ours(r"C:\Program Files\HFS Drive\hfsdrive-tray.exe,-2") && is_ours(r"D:\HFSDrive-Tray.exe,-2"));
        for other in ["", r"C:\Program Files\HFS Drive\hfsdrive-tray.exe,0", r"C:\hfsdrive\apple.ico", r"C:\hfsdrive\apple.dll,-2", "hfsdrive"] {
            assert!(!is_ours(other), "{other}");
        }
    }

    #[test]
    fn both_come_and_go_with_the_drives() {
        let classes = format!("Software\\HFS Drive Test {} explorer", std::process::id());
        let eject = format!("{classes}\\{COMMANDS}\\{EJECT}");
        let symbol = |l: char| get(&format!("{classes}\\{SYMBOLS}\\{l}\\DefaultIcon"), "");
        let is_shown = |l: char| symbol(l).is_some_and(|s| is_ours(&s) && s.contains(":\\"));
        show(&classes, &[]).unwrap();
        show(&classes, &['E', 'Z']).unwrap();
        assert_eq!(get(&eject, "AppliesTo"), Some(applies_to(&['E', 'Z'])));
        assert!(get(&eject, "MUIVerb").is_some() && get(&eject, "Icon").is_some_and(|i| i.ends_with(".exe,0")));
        assert!(get(&format!("{eject}\\command"), "").is_some_and(|c| c.starts_with('"') && c.ends_with(".exe\" --eject %1")));
        assert!(is_shown('E') && is_shown('Z') && symbol('F').is_none());

        // Other programs can add something lasting next to it, and it stays.
        let others = [COMMANDS, SYMBOLS].map(|place| format!("{classes}\\{place}\\Other"));
        others.iter().for_each(|key| win::create_registry_key(HKEY_CURRENT_USER, key).unwrap());
        // So do a symbol and a name that somebody has chosen for a letter.
        let [chosen, name] = ["F\\DefaultIcon", "G\\DefaultLabel"].map(|key| format!("{classes}\\{SYMBOLS}\\{key}"));
        set(&chosen, "", "C:\\apple.ico").unwrap();
        set(&name, "", "Fotos").unwrap();
        show(&classes, &['E', 'F', 'G']).unwrap();
        assert_eq!(get(&eject, "AppliesTo"), Some(applies_to(&['E', 'F', 'G'])));
        assert!(is_shown('E') && is_shown('G') && symbol('Z').is_none());
        show(&classes, &[]).unwrap();
        assert_eq!((get(&eject, "AppliesTo"), get(&format!("{eject}\\command"), "")), (None, None));
        assert_eq!((symbol('E'), symbol('F').as_deref(), symbol('G')), (None, Some("C:\\apple.ico"), None));
        assert_eq!(get(&name, "").as_deref(), Some("Fotos"));
        others.iter().for_each(|key| set(key, "is still", "there").unwrap());
        win::delete_registry_key(HKEY_CURRENT_USER, &classes).unwrap();
    }
}
