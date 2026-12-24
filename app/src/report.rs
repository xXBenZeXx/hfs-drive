//! A report that helps to find an error on another computer: a text file with facts about the
//! computer, its disks and the log. It is meant to be passed on, so nothing in it may be private.

use crate::protocol::PIPE;
use crate::{log, pipe, service, t, win, winfsp};
use std::io;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::mpsc;
use std::time::Duration;
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
use windows_sys::Win32::Storage::FileSystem::GetLogicalDrives;
use windows_sys::Win32::System::Com::CoTaskMemFree;
use windows_sys::Win32::System::Registry::HKEY_LOCAL_MACHINE;
use windows_sys::Win32::UI::Shell::{FOLDERID_Desktop, SHGetKnownFolderPath};

/// So many lines from the end of a log are enough.
const LINES: usize = 400;
/// The service itself waits for slow disks, but not as long as this.
const PATIENCE: Duration = Duration::from_secs(20);

fn introduction() -> String {
    t!(
        "This report helps to find an error in HFS Drive. It is plain text, so you can read it before you pass it on.

It contains: the version of Windows, the model, size and layout of the connected disks and opened disk images, and what HFS Drive has noted, with date and time.
It does not contain: passwords, names of files, folders, volumes or users, contents of files, or serial numbers.",
        "Dieser Bericht hilft, einen Fehler in HFS Drive zu finden. Er ist reiner Text und lässt sich vor dem Weitergeben lesen.

Er enthält: die Version von Windows, Modell, Größe und Aufteilung der angeschlossenen Datenträger und geöffneten Abbilder, und was HFS Drive protokolliert hat, mit Datum und Uhrzeit.
Er enthält nicht: Passwörter, Namen von Dateien, Ordnern, Volumes oder Benutzern, Inhalte von Dateien oder Seriennummern.",
    )
}

/// The whole report. Everything after the introduction is in English, like the log. `images` has facts
/// about disk images, which only the symbol next to the clock knows.
pub fn text(images: &[String]) -> String {
    let parts = [
        ("Computer", computer()),
        ("Disks", disks()),
        ("Disk images", if images.is_empty() { vec!["none".into()] } else { images.to_vec() }),
        ("Log of the service", end_of(&service::log_file())),
        ("Log of the symbol next to the clock", end_of(&log::file_of_user())),
    ];
    let mut out = format!("HFS Drive {}, {}\n\n{}\n", env!("CARGO_PKG_VERSION"), log::now(), introduction());
    for (title, lines) in parts {
        out += &format!("\n== {title}\n{}\n", lines.join("\n"));
    }
    out.replace('\n', "\r\n")
}

fn disks() -> Vec<String> {
    let (tx, rx) = mpsc::channel();
    // If the service is stuck, it never answers. That is when a report is needed the most.
    std::thread::spawn(move || tx.send(pipe::describe(PIPE)));
    match rx.recv_timeout(PATIENCE) {
        Ok(Ok(lines)) => lines,
        Ok(Err(e)) => vec![format!("the service does not answer: {e}")],
        Err(_) => vec!["the service is stuck".into()],
    }
}

fn computer() -> Vec<String> {
    const WINDOWS: &str = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion";
    const ENVIRONMENT: &str = "SYSTEM\\CurrentControlSet\\Control\\Session Manager\\Environment";
    let text = |key, name| win::registry_text(HKEY_LOCAL_MACHINE, key, name).unwrap_or_default();
    let update = win::registry_number(HKEY_LOCAL_MACHINE, WINDOWS, "UBR").unwrap_or(0);
    let letters = unsafe { GetLogicalDrives() };
    let letters: Vec<String> = ('A'..='Z').filter(|&c| letters >> (c as u32 - 'A' as u32) & 1 != 0).map(String::from).collect();
    vec![
        format!(
            "Windows {}.{update}, {} {}, {}, language {:#x}",
            text(WINDOWS, "CurrentBuildNumber"),
            text(WINDOWS, "DisplayVersion"),
            text(WINDOWS, "EditionID"),
            text(ENVIRONMENT, "PROCESSOR_ARCHITECTURE"),
            unsafe { GetUserDefaultUILanguage() }
        ),
        format!("WinFsp: {}", winfsp::version().unwrap_or_else(|e| e.to_string())),
        format!("Service: {}", service::state().unwrap_or_else(|e| e.to_string())),
        format!("Drive letters in use: {}", letters.join(" ")),
    ]
}

/// The last lines of a log.
fn end_of(log: &Path) -> Vec<String> {
    let files = [log.with_extension("old.txt"), log.to_path_buf()];
    let text: String = files.iter().filter_map(|f| std::fs::read(f).ok()).map(|b| String::from_utf8_lossy(&b).into_owned()).collect();
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return vec!["empty".into()];
    }
    lines[lines.len().saturating_sub(LINES)..].iter().map(|l| without_names(l)).collect()
}

/// Takes the names of users out of paths, and serial numbers out of the names of devices. Newer
/// versions do not write them into the log in the first place.
fn without_names(line: &str) -> String {
    let (mut out, mut rest) = (String::new(), line);
    // The name can contain spaces, so it ends where the next folder begins.
    while let Some(at) = ["\\Users\\", "/Users/"].iter().filter_map(|u| rest.find(u)).min() {
        let (before, name) = rest.split_at(at + 7);
        out += before;
        out.push('…');
        rest = name.find(['\\', '/']).map_or("", |end| &name[end..]);
    }
    out += rest;
    let word = |w: &str| {
        let (word, end) = w.split_at(w.trim_end_matches([')', ',', '.']).len());
        match word.rsplit_once('\\') {
            Some((device, _)) if device.contains('\\') && !word.contains(":\\") && !word.contains('…') => format!("{device}\\…{end}"),
            _ => w.into(),
        }
    };
    out.split(' ').map(word).collect::<Vec<_>>().join(" ")
}

/// Writes the report to the desktop, or to another place if that is not possible.
pub fn save(images: &[String]) -> io::Result<PathBuf> {
    let (text, time) = (text(images), log::now().replace(':', "-"));
    let name = format!("{} {time}.txt", t!("HFS Drive report", "HFS Drive Fehlerbericht"));
    let write = |folder: PathBuf| {
        let file = folder.join(&name);
        std::fs::write(&file, &text).map(|()| file)
    };
    desktop().and_then(write).or_else(|_| write(std::env::temp_dir()))
}

fn desktop() -> io::Result<PathBuf> {
    unsafe {
        let mut path = null_mut();
        let r = SHGetKnownFolderPath(&FOLDERID_Desktop, 0, null_mut(), &mut path);
        let folder = win::path(win::chars(path));
        CoTaskMemFree(path.cast());
        if r < 0 { Err(io::ErrorKind::NotFound.into()) } else { Ok(folder) }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_serial_numbers_are_taken_out() {
        let all = [
            // This is what older versions wrote when Windows refused to switch off a stick.
            (
                "disk 3 stays connected: Windows refused (result 23, reason 8, USBSTOR\\Disk&Ven_Samsung&Prod_Flash_Drive&Rev_1100\\0123456789ABCDEF&0)",
                "disk 3 stays connected: Windows refused (result 23, reason 8, USBSTOR\\Disk&Ven_Samsung&Prod_Flash_Drive&Rev_1100\\…)",
            ),
            ("crash at C:\\Users\\Erika Muster\\AppData\\a.exe, line 3", "crash at C:\\Users\\…\\AppData\\a.exe, line 3"),
            ("at C:/Users/erika/x.rs and C:\\Users\\erika", "at C:/Users/…/x.rs and C:\\Users\\…"),
            ("C:\\Program Files\\HFS Drive\\hfsdrive.exe", "C:\\Program Files\\HFS Drive\\hfsdrive.exe"),
            ("2026-12-24 01:49:08 3.2.0: F (Ready(None))", "2026-12-24 01:49:08 3.2.0: F (Ready(None))"),
            ("", ""),
        ];
        for (before, after) in all {
            assert_eq!(without_names(before), after);
        }
    }

    #[test]
    fn only_the_end_of_a_log() {
        let folder = std::env::temp_dir().join(format!("hfsdrive-report-{}", std::process::id()));
        std::fs::create_dir_all(&folder).unwrap();
        let log = folder.join("log.txt");
        assert_eq!(end_of(&log), ["empty"]);
        std::fs::write(folder.join("log.old.txt"), (0..300).map(|i| format!("old {i}\n")).collect::<String>()).unwrap();
        std::fs::write(&log, (0..300).map(|i| format!("new {i}\r\n")).collect::<String>()).unwrap();
        let lines = end_of(&log);
        assert_eq!((lines.len(), lines[0].as_str(), lines[99].as_str(), lines[399].as_str()), (LINES, "old 200", "old 299", "new 299"));
        std::fs::remove_dir_all(&folder).unwrap();
    }
}
