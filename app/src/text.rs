//! Everything the user gets to read, in German and English.

use crate::protocol::{Entry, Notice, Problem, State};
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

/// What Windows says about an error, without the number that Rust adds.
pub fn error(e: &std::io::Error) -> String {
    let text = e.to_string();
    text.split(" (os error").next().unwrap_or_default().trim_end().into()
}

/// A number with a sign after every three digits, as people write it.
pub fn number(n: u64) -> String {
    let digits = n.to_string();
    let mut out = String::new();
    for (i, c) in digits.chars().enumerate() {
        if i > 0 && (digits.len() - i).is_multiple_of(3) {
            out.push(if german() { '.' } else { ',' });
        }
        out.push(c);
    }
    out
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
        State::Ready(Some(ReadOnly::ChangesLost)) => t!("Older state, read-only", "Älterer Stand, nur Lesen"),
        s if s.has_gaps() => t!("Damaged, read-only", "Beschädigt, nur Lesen"),
        State::Ready(Some(_)) => t!("Read-only", "Nur Lesen"),
        State::Opening => t!("Is being opened", "Wird geöffnet"),
        State::Encrypted => t!("Encrypted", "Verschlüsselt"),
        State::Ejected | State::StillConnected => t!("Ejected", "Ausgeworfen"),
        State::Unsupported(_) | State::Failed(_) => t!("Cannot be opened", "Lässt sich nicht öffnen"),
    }
}

/// Size and state of a volume.
pub fn summary(e: &Entry) -> String {
    if e.size == 0 { state(e) } else { format!("{}, {}", size(e.size), state(e)) }
}

/// Windows uses another part of a disk that was ejected here.
pub fn still_connected() -> String {
    t!(
        "Windows still uses the disk. Before you unplug it, use “Safely Remove Hardware” in the taskbar.",
        "Windows verwendet den Datenträger noch. Vor dem Abziehen „Hardware sicher entfernen“ in der Taskleiste verwenden.",
    )
}

/// The same as [`explanation`], where disk images need other words.
fn about_image(e: &Entry) -> Option<String> {
    Some(match e.state {
        State::Ready(Some(ReadOnly::ListDamaged)) => t!(
            "The list of files in it is damaged. Some files may be missing or incomplete, and everything else can still be copied. HFS Drive only reads images and backups, so nothing in them is ever changed.",
            "Die Liste der Dateien darin ist beschädigt. Vielleicht fehlen einzelne Dateien oder sind unvollständig, alles andere lässt sich noch kopieren. HFS Drive liest Abbilder und Backups nur, geändert wird darin nichts.",
        ),
        State::Ready(Some(ReadOnly::ChangesLost)) => t!(
            "The part with the newest changes cannot be read. HFS Drive shows the state before them, so files that were changed last may be missing or old. Everything else can still be copied. HFS Drive only reads images and backups, so nothing in them is ever changed.",
            "Der Teil mit den neuesten Änderungen ist nicht lesbar. HFS Drive zeigt den Stand davor. Zuletzt geänderte Dateien fehlen deshalb vielleicht oder sind älter. Alles andere lässt sich noch kopieren. HFS Drive liest Abbilder und Backups nur, geändert wird darin nichts.",
        ),
        State::Ready(r) if r != Some(ReadOnly::OldDamaged) => t!(
            "Files can be copied from it. HFS Drive only reads images and backups, so nothing in them is ever changed.",
            "Dateien lassen sich daraus kopieren. HFS Drive liest Abbilder und Backups nur, geändert wird darin nichts.",
        ),
        // The size of what is inside is only known if the image itself has no password.
        State::Encrypted if e.size == 0 => t!(
            "Enter the password that was chosen when the image or backup was set up.",
            "Zum Öffnen das Passwort eingeben, das beim Einrichten des Abbilds oder Backups festgelegt wurde.",
        ),
        State::Failed(p) => match p {
            Problem::Damaged => t!(
                "It is damaged or incomplete. If it was downloaded or copied, it may help to do that again.",
                "Es ist beschädigt oder unvollständig. Wurde es heruntergeladen oder kopiert, hilft es vielleicht, das zu wiederholen.",
            ),
            Problem::Unreadable | Problem::Other => t!(
                "HFS Drive cannot read it. Check whether the drive or the NAS it is on can still be reached.",
                "HFS Drive kann es nicht lesen. Bitte prüfen, ob das Laufwerk oder das NAS, auf dem es liegt, noch erreichbar ist.",
            ),
            Problem::NoAccess => t!(
                "You do not have the permission to read it. On a NAS, it often belongs to the account that the Mac uses for its backups. Sign in to the NAS with that account.",
                "Die Berechtigung zum Lesen fehlt. Auf einem NAS gehört es oft dem Konto, das der Mac für seine Backups verwendet. Dann bitte mit diesem Konto am NAS anmelden.",
            ),
            Problem::InUse => t!(
                "Another program is using it, for example because it is still being downloaded. Close that program and try again.",
                "Ein anderes Programm verwendet es, zum Beispiel weil es noch heruntergeladen wird. Bitte dieses Programm schließen und es noch einmal versuchen.",
            ),
            Problem::NothingInside => t!(
                "There is nothing in the formats HFS, Mac OS Extended or APFS in it. It may also be incomplete, for example after an interrupted download.",
                "Darin ist nichts in den Formaten HFS, Mac OS Extended oder APFS. Vielleicht ist es auch unvollständig, zum Beispiel nach einem abgebrochenen Download.",
            ),
            Problem::Unsupported => t!(
                "HFS Drive does not know this kind of image or backup.",
                "Diese Art von Abbild oder Backup kennt HFS Drive nicht.",
            ),
            _ => return None,
        },
        _ => return None,
    })
}

/// What the state means and what the user can do about it.
pub fn explanation(e: &Entry) -> String {
    if let Some(text) = Some(e).filter(|e| e.image).and_then(about_image) {
        return text;
    }
    let repair = || {
        t!(
            "On a Mac, First Aid in Disk Utility can repair the drive.",
            "Am Mac kann „Erste Hilfe“ im Festplattendienstprogramm das Laufwerk reparieren.",
        )
    };
    match e.state {
        State::Ready(None) if e.apfs => t!(
            "Files on this drive can be copied, changed and deleted. For APFS, this is still experimental, so keep a copy of all files somewhere else. Always eject the drive before you unplug it.",
            "Dateien auf diesem Laufwerk lassen sich kopieren, ändern und löschen. Bei APFS ist das noch experimentell, also von allen Dateien woanders eine Kopie behalten. Das Laufwerk vor dem Abziehen immer auswerfen.",
        ),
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
                "Writing was stopped because the drive reported an error. Check the files that were changed last. Copying from it is still possible.",
                "Das Schreiben wurde beendet, weil das Laufwerk einen Fehler gemeldet hat. Bitte die zuletzt geänderten Dateien prüfen. Kopieren geht weiterhin.",
            ),
            ReadOnly::Unconfirmed => t!(
                "Files can be copied from this drive. Writing is not possible because HFS Drive does not know exactly how the encrypted contents are arranged.",
                "Dateien lassen sich von diesem Laufwerk kopieren. Schreiben geht nicht, weil HFS Drive nicht genau weiß, wie der verschlüsselte Inhalt angeordnet ist.",
            ),
            ReadOnly::Apfs => t!(
                "Files can be copied from this drive. Nothing on it can be changed until you allow writing. For APFS, the format of newer Macs, writing is still experimental.",
                "Dateien lassen sich von diesem Laufwerk kopieren. Geändert werden kann darauf nichts, solange Schreiben nicht erlaubt ist. Bei APFS, dem Format neuerer Macs, ist das noch experimentell.",
            ),
            ReadOnly::OldFormat => t!(
                "Files can be copied from this drive. It uses HFS, the format of Macs from before 1998. HFS Drive only reads it, so nothing on it is ever changed.",
                "Dateien lassen sich von diesem Laufwerk kopieren. Es verwendet HFS, das Format der Macs aus der Zeit vor 1998. HFS Drive liest es nur, geändert wird darauf nichts.",
            ),
            ReadOnly::OldDamaged => t!(
                "Files can be copied, but the list of files is damaged, so some of them may be missing.",
                "Dateien lassen sich kopieren, aber die Liste der Dateien ist beschädigt. Deshalb fehlen vielleicht einige.",
            ),
            ReadOnly::ListDamaged => t!(
                "The list of files on this drive is damaged. Some files may be missing or incomplete, and everything else can still be copied. It is best to choose “Copy everything” first. After that, First Aid in Disk Utility on a Mac can try to repair the drive.",
                "Die Liste der Dateien auf diesem Laufwerk ist beschädigt. Vielleicht fehlen einzelne Dateien oder sind unvollständig, alles andere lässt sich noch kopieren. Am besten zuerst „Alles sichern“ wählen. Danach kann „Erste Hilfe“ im Festplattendienstprogramm am Mac versuchen, das Laufwerk zu reparieren.",
            ),
            ReadOnly::ChangesLost => t!(
                "The part of this drive with the newest changes cannot be read. HFS Drive shows the state before them, so files that were changed last may be missing or old. Everything else can still be copied. It is best to choose “Copy everything” first. After that, First Aid in Disk Utility on a Mac can try to repair the drive.",
                "Der Teil dieses Laufwerks mit den neuesten Änderungen ist nicht lesbar. HFS Drive zeigt den Stand davor. Zuletzt geänderte Dateien fehlen deshalb vielleicht oder sind älter. Alles andere lässt sich noch kopieren. Am besten zuerst „Alles sichern“ wählen. Danach kann „Erste Hilfe“ im Festplattendienstprogramm am Mac versuchen, das Laufwerk zu reparieren.",
            ),
            ReadOnly::ApfsSpecial => t!(
                "Files can be copied from this drive. HFS Drive cannot change anything on it. It belongs to a Mac or to Time Machine, or has something on it that HFS Drive does not know well enough.",
                "Dateien lassen sich von diesem Laufwerk kopieren. Ändern kann HFS Drive darauf nichts. Es gehört zu einem Mac oder zu Time Machine, oder es enthält etwas, das HFS Drive nicht gut genug kennt.",
            ),
        },
        State::Opening => t!("This can take a moment.", "Das kann einen Moment dauern."),
        State::Encrypted => t!(
            "Enter the password to open this drive. The recovery key works as well.",
            "Zum Öffnen das Passwort eingeben. Der Wiederherstellungsschlüssel geht auch.",
        ),
        State::Ejected if !e.external => t!("The drive letter is free again.", "Der Laufwerksbuchstabe ist wieder frei."),
        State::Ejected => t!("The drive can be unplugged now.", "Das Laufwerk kann jetzt abgezogen werden."),
        State::StillConnected => still_connected(),
        State::Unsupported(_) => t!(
            "This drive belongs to a RAID that was set up on a Mac. HFS Drive cannot open it.",
            "Dieses Laufwerk gehört zu einem RAID, das an einem Mac eingerichtet wurde. HFS Drive kann es nicht öffnen.",
        ),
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
            Problem::NothingInside => t!(
                "There is nothing in the formats HFS, Mac OS Extended or APFS in it.",
                "Darin ist nichts in den Formaten HFS, Mac OS Extended oder APFS.",
            ),
            Problem::NoAccess | Problem::InUse => t!(
                "Another program is using the drive. Close it and plug the drive in again.",
                "Ein anderes Programm verwendet das Laufwerk. Bitte dieses Programm schließen und das Laufwerk neu anschließen.",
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
                "There was an error, so something is missing. Check the files that were copied last.",
                "Es gab einen Fehler, deshalb fehlt etwas. Bitte die zuletzt kopierten Dateien prüfen.",
            ),
        ),
        Notice::Changed => (
            t!("{label} is being changed", "{label} wird gerade geändert"),
            t!(
                "A Mac is writing to this backup. Wait until it is done, then eject it here and open it again. Files that are copied until then may be damaged.",
                "Ein Mac schreibt in dieses Backup. Bitte warten, bis er fertig ist, es dann hier auswerfen und neu öffnen. Was bis dahin kopiert wird, kann fehlerhaft sein.",
            ),
        ),
        Notice::Searching => (
            t!("{label} is being checked", "{label} wird durchsucht"),
            t!(
                "A part of the list of files cannot be read. HFS Drive is looking for everything that is left, and that can take some minutes.",
                "Ein Teil der Liste der Dateien ist nicht lesbar. HFS Drive sucht alles, was noch da ist. Das kann einige Minuten dauern.",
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
