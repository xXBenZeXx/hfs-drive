//! Everything the user gets to read, in German and English.

use crate::protocol::{Entry, Notice, Problem, State};
use hfsplus::partition::Content;
use hfsplus::volume::ReadOnly;
use std::sync::OnceLock;
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;

pub fn german() -> bool {
    static GERMAN: OnceLock<bool> = OnceLock::new();
    *GERMAN.get_or_init(|| match std::env::var("HFSDRIVE_LANGUAGE") {
        Ok(l) => l == "de",
        Err(_) => unsafe { GetUserDefaultUILanguage() & 0x3FF == 7 },
    })
}

/// Picks the English or the German version.
#[macro_export]
macro_rules! t {
    ($en:literal, $de:literal $(,)?) => {
        if $crate::text::german() { format!($de) } else { format!($en) }
    };
}

pub const NAME: &str = "HFS Drive";
pub const WINFSP: &str = "WinFsp - Windows File System Proxy, Copyright (C) Bill Zissimopoulos";
pub const WINFSP_LINK: &str = "https://github.com/winfsp/winfsp";

/// Name of a volume, with its drive letter if it has one.
pub fn name(e: &Entry) -> String {
    let label = if e.label.trim().is_empty() { t!("Mac drive", "Mac-Laufwerk") } else { e.label.clone() };
    match e.letter {
        Some(l) => format!("{label} ({l}:)"),
        None => label,
    }
}

pub fn size(bytes: u64) -> String {
    // Like the Explorer, which counts in steps of 1024.
    let units = ["KB", "MB", "GB", "TB"];
    let mut v = bytes as f64 / 1024.0;
    let mut unit = 0;
    while v >= 1000.0 && unit < 3 {
        v /= 1024.0;
        unit += 1;
    }
    let text = if v < 10.0 { format!("{v:.2}") } else if v < 100.0 { format!("{v:.1}") } else { format!("{v:.0}") };
    let text = if german() { text.replace('.', ",") } else { text };
    format!("{text} {}", units[unit])
}

/// A few words about the state of a volume.
pub fn state(e: &Entry) -> String {
    match e.state {
        State::Ready(None) => t!("Reading and writing", "Lesen und Schreiben"),
        State::Ready(Some(_)) => t!("Read-only", "Nur Lesen"),
        State::Opening => t!("Is being opened", "Wird geöffnet"),
        State::Encrypted => t!("Encrypted", "Verschlüsselt"),
        State::Ejected => t!("Ejected", "Ausgeworfen"),
        State::Unsupported(_) | State::Failed(_) => t!("Cannot be opened", "Lässt sich nicht öffnen"),
    }
}

/// What the state means and what the user can do about it.
pub fn explanation(e: &Entry) -> String {
    let repair = || {
        t!(
            "On a Mac, First Aid in Disk Utility can repair the drive.",
            "Am Mac kann „Erste Hilfe“ im Festplattendienstprogramm das Laufwerk reparieren.",
        )
    };
    match e.state {
        State::Ready(None) => t!(
            "Files on this drive can be copied, changed and deleted. Always eject the drive before you unplug it.",
            "Dateien auf diesem Laufwerk lassen sich kopieren, ändern und löschen. Das Laufwerk vor dem Abziehen immer auswerfen.",
        ),
        State::Ready(Some(r)) => match r {
            ReadOnly::Requested if e.locked => t!(
                "The drive is write-protected, for example by a switch on the card or stick. Files can still be copied from it.",
                "Das Laufwerk ist schreibgeschützt, zum Beispiel durch einen Schalter an der Karte oder am Stick. Dateien lassen sich trotzdem davon kopieren.",
            ),
            ReadOnly::Requested => t!(
                "Files can be copied from this drive. Nothing on it can be changed until you allow writing.",
                "Dateien lassen sich von diesem Laufwerk kopieren. Geändert werden kann darauf nichts, solange Schreiben nicht erlaubt ist.",
            ),
            ReadOnly::NotEjected => t!(
                "Files can be copied from this drive. Writing is not possible because it was not ejected properly the last time. Connect it to a Mac once, let it check the drive, and eject it there.",
                "Dateien lassen sich von diesem Laufwerk kopieren. Schreiben geht nicht, weil es beim letzten Mal nicht richtig ausgeworfen wurde. Das Laufwerk einmal an einen Mac anschließen, dort prüfen lassen und auswerfen.",
            ),
            ReadOnly::JournalUnusable | ReadOnly::MarkedDamaged | ReadOnly::HeaderDamaged => {
                t!(
                    "Files can be copied from this drive. Writing is not possible because the drive has errors. ",
                    "Dateien lassen sich von diesem Laufwerk kopieren. Schreiben geht nicht, weil das Laufwerk Fehler hat. ",
                ) + &repair()
            }
            ReadOnly::Locked => t!(
                "Files can be copied from this drive. Writing is not possible because the drive was locked on a Mac.",
                "Dateien lassen sich von diesem Laufwerk kopieren. Schreiben geht nicht, weil das Laufwerk an einem Mac gesperrt wurde.",
            ),
            ReadOnly::ExternalJournal => t!(
                "Files can be copied from this drive. Writing is not possible because it keeps its journal on another drive.",
                "Dateien lassen sich von diesem Laufwerk kopieren. Schreiben geht nicht, weil sein Journal auf einem anderen Laufwerk liegt.",
            ),
            ReadOnly::OldWrapper => t!(
                "Files can be copied from this drive. Writing is not possible because it was set up for Mac OS 8 or 9.",
                "Dateien lassen sich von diesem Laufwerk kopieren. Schreiben geht nicht, weil es für Mac OS 8 oder 9 eingerichtet wurde.",
            ),
            ReadOnly::Protected => t!(
                "Files can be copied from this drive. Writing is not possible because its files are encrypted one by one.",
                "Dateien lassen sich von diesem Laufwerk kopieren. Schreiben geht nicht, weil seine Dateien einzeln verschlüsselt sind.",
            ),
            ReadOnly::WriteFailed => t!(
                "Writing was stopped because the drive reported an error. Files can still be copied from it.",
                "Das Schreiben wurde beendet, weil das Laufwerk einen Fehler gemeldet hat. Dateien lassen sich weiterhin davon kopieren.",
            ),
            ReadOnly::Unconfirmed => t!(
                "Files can be copied from this drive. Writing is not possible because HFS Drive does not know exactly how the encrypted contents are arranged.",
                "Dateien lassen sich von diesem Laufwerk kopieren. Schreiben geht nicht, weil HFS Drive nicht genau weiß, wie der verschlüsselte Inhalt angeordnet ist.",
            ),
            ReadOnly::Apfs => t!(
                "Files can be copied from this drive. HFS Drive cannot change anything on it, because it uses APFS, the format of newer Macs.",
                "Dateien lassen sich von diesem Laufwerk kopieren. Ändern kann HFS Drive darauf nichts, weil es APFS verwendet, das Format neuerer Macs.",
            ),
        },
        State::Opening => t!("This can take a moment.", "Das kann einen Moment dauern."),
        State::Encrypted => t!(
            "Enter the password to open this drive. The recovery key works as well.",
            "Zum Öffnen das Passwort eingeben. Der Wiederherstellungsschlüssel geht auch.",
        ),
        State::Ejected => t!("The drive can be unplugged now.", "Das Laufwerk kann jetzt abgezogen werden."),
        State::Unsupported(c) => match c {
            Content::AppleRaid => t!(
                "This drive belongs to a RAID that was set up on a Mac. HFS Drive cannot open it.",
                "Dieses Laufwerk gehört zu einem RAID, das an einem Mac eingerichtet wurde. HFS Drive kann es nicht öffnen.",
            ),
            _ => t!(
                "This drive uses HFS, the format that came before Mac OS Extended. HFS Drive cannot open it.",
                "Dieses Laufwerk verwendet HFS, das Format vor Mac OS Extended. HFS Drive kann es nicht öffnen.",
            ),
        },
        State::Failed(p) => match p {
            Problem::Damaged => {
                t!("The drive is damaged. ", "Das Laufwerk ist beschädigt. ") + &repair()
            }
            Problem::Unreadable => t!(
                "The drive does not respond correctly. Try another cable or another USB port. If that does not help, the drive may be failing.",
                "Das Laufwerk antwortet nicht richtig. Ein anderes Kabel oder einen anderen USB-Anschluss versuchen. Hilft das nicht, ist das Laufwerk vielleicht defekt.",
            ),
            Problem::HalfEncrypted => t!(
                "A Mac has not finished encrypting or decrypting this drive. Connect it to the Mac and wait until it is done.",
                "Ein Mac ist mit dem Verschlüsseln oder Entschlüsseln dieses Laufwerks noch nicht fertig. Das Laufwerk an den Mac anschließen und warten, bis er fertig ist.",
            ),
            Problem::Unsupported => t!(
                "The drive uses a variant of Mac OS Extended or APFS that HFS Drive does not know, or it belongs to a Fusion Drive.",
                "Das Laufwerk verwendet eine Variante von Mac OS Extended oder APFS, die HFS Drive nicht kennt, oder es gehört zu einem Fusion Drive.",
            ),
            Problem::NoFreeLetter => t!(
                "All drive letters are taken. Eject another drive and plug this one in again.",
                "Alle Laufwerksbuchstaben sind vergeben. Ein anderes Laufwerk auswerfen und dieses neu anschließen.",
            ),
            Problem::NoWinFsp => t!(
                "WinFsp is missing. Please install HFS Drive again.",
                "WinFsp fehlt. Bitte HFS Drive neu installieren.",
            ),
            Problem::Other => t!(
                "The drive could not be opened. The log file has the details.",
                "Das Laufwerk konnte nicht geöffnet werden. Einzelheiten stehen in der Protokolldatei.",
            ),
        },
    }
}

/// Title and text for something that went wrong while a drive was in use.
pub fn notice(kind: Notice, label: &str) -> (String, String) {
    match kind {
        Notice::Unplugged => (
            t!("{label} was unplugged too early", "{label} wurde zu früh abgezogen"),
            t!(
                "The last changes may be missing. Plug the drive in again and check the files. Always eject it first.",
                "Die letzten Änderungen fehlen vielleicht. Das Laufwerk wieder anschließen und die Dateien prüfen. Vorher immer auswerfen.",
            ),
        ),
        Notice::LostData => (
            t!("Not everything was written to {label}", "Auf {label} wurde nicht alles geschrieben"),
            t!(
                "The drive reported an error. Check the files that were copied last.",
                "Das Laufwerk hat einen Fehler gemeldet. Bitte die zuletzt kopierten Dateien prüfen.",
            ),
        ),
    }
}

pub fn files_open(n: usize) -> String {
    if n == 1 {
        t!("One file on this drive is still open.", "Eine Datei auf diesem Laufwerk ist noch geöffnet.")
    } else {
        t!("{n} files on this drive are still open.", "{n} Dateien auf diesem Laufwerk sind noch geöffnet.")
    }
}

pub fn no_service() -> String {
    t!(
        "The background service of HFS Drive does not respond. Restart the computer. If that does not help, install HFS Drive again.",
        "Der Hintergrunddienst von HFS Drive antwortet nicht. Den Computer neu starten. Hilft das nicht, HFS Drive neu installieren.",
    )
}
