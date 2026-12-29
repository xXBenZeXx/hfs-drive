//! The windows around erasing a drive and setting it up for a Mac: which one, how, whether that is really meant, how far it is, and
//! what came out. They run in a thread of their own, so that the symbol next to the clock can still be used. The work is done by
//! the service, and Windows asks for an administrator first.

use crate::dialog::{self, CHOICE, Counted, Dialog, SETUP};
use crate::protocol::{DiskEntry, Fitness, PIPE, Part, Setup, SetupEnd};
use crate::split::{self, Answer};
use crate::win::{self, wide};
use crate::window::{self, BUTTON, EDIT, Look, SS_ICON, SS_NOPREFIX, STATIC, Template};
use crate::{pipe, t, text, tray};
use hfsplus::Error;
use hfsplus::create::{Kind, check_label};
use std::cell::RefCell;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, mpsc};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{EnableWindow, SetFocus};
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// One after the other is enough.
static RUNNING: AtomicBool = AtomicBool::new(false);
/// The window about it.
static WINDOW: AtomicUsize = AtomicUsize::new(0);
/// The number of the disk that is being set up, or whose result somebody is looking at. 0 is not a disk.
static CURRENT: AtomicU32 = AtomicU32::new(0);
/// The longest name that can be typed. Longer ones are possible, but nobody can read them in the Explorer.
const LONGEST: usize = 100;
/// If there are more new parts than this, the last window does not offer to open every one of them.
const MOST_TO_OPEN: usize = 4;

/// Whether there is a window about this disk anyway. Then new volumes on it do not need a message as well.
pub fn is_about(number: u32) -> bool {
    CURRENT.load(Ordering::Relaxed) == number
}

/// Begins with the choice of a drive, or puts the window in front.
pub fn start() {
    if RUNNING.swap(true, Ordering::Relaxed) {
        return dialog::show_again(&WINDOW);
    }
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            CURRENT.store(0, Ordering::Relaxed);
            RUNNING.store(false, Ordering::Relaxed);
        }
    }
    std::thread::spawn(|| {
        let _done = Done;
        while run() {
            CURRENT.store(0, Ordering::Relaxed);
        }
    });
}

/// Name and size of a disk.
pub fn name(d: &DiskEntry) -> String {
    let name = if d.name.is_empty() { t!("Drive", "Laufwerk") } else { d.name.clone() };
    format!("{name} ({})", text::size(d.size))
}

/// Some disks need a while to answer, and then they are not in the list.
pub fn not_answering() -> String {
    t!(
        "Another drive does not respond at the moment, so it is not in the list. This can take some minutes.",
        "Ein weiteres Laufwerk antwortet gerade nicht und fehlt deshalb in der Liste. Das kann einige Minuten dauern.",
    )
}

/// Everything on a disk that somebody could miss.
pub fn contents(d: &DiskEntry) -> String {
    let all = names_on(d);
    if all.is_empty() { t!("Windows cannot show anything on it.", "Windows kann darauf nichts anzeigen.") } else { all.join(", ") }
}

fn names_on(d: &DiskEntry) -> Vec<String> {
    let one = |(letter, label): &(Option<char>, String)| {
        let label = if label.trim().is_empty() { t!("without a name", "ohne Namen") } else { label.clone() };
        letter.map_or(label.clone(), |l| format!("{label} ({l}:)"))
    };
    d.volumes.iter().map(one).collect()
}

/// The same for one line. The last question names all of them.
pub fn contents_in_short(d: &DiskEntry) -> String {
    let (all, some) = (names_on(d), 3);
    if all.len() <= some + 1 {
        return contents(d);
    }
    let (first, n) = (all[..some].join(", "), all.len() - some);
    t!("{first} and {n} more", "{first} und {n} weitere")
}

fn tell(headline: String, text: String, again: Option<(String, String)>, warning: bool) -> bool {
    let choices = again.into_iter().map(|(name, note)| (CHOICE, name, note)).collect();
    Dialog { headline, text, choices, warning, is_over: true, ..Dialog::default() }.show_in(&WINDOW) == CHOICE
}

fn try_again() -> Option<(String, String)> {
    Some((t!("Try again", "Noch einmal versuchen"), String::new()))
}

/// From the choice to the result. Returns whether the user wants to begin again.
fn run() -> bool {
    let (disks, silent) = match pipe::disks(PIPE) {
        Ok(d) => d,
        Err(_) => return tell(t!("That did not work", "Das hat nicht geklappt"), text::no_service(), None, true),
    };
    let look_again = || (t!("Look again", "Noch einmal suchen"), String::new());
    if disks.is_empty() && silent > 0 {
        return tell(t!("A drive does not respond", "Ein Laufwerk antwortet nicht"), not_answering(), Some(look_again()), true);
    }
    if disks.is_empty() {
        return tell(
            t!("No suitable drive found", "Kein passendes Laufwerk gefunden"),
            t!(
                "Connect a USB drive or insert an SD card. HFS Drive never erases disks inside of the computer.",
                "Ein USB-Laufwerk anschließen oder eine SD-Karte einlegen. Datenträger im Inneren des Computers löscht HFS Drive nie.",
            ),
            Some(look_again()),
            false,
        );
    }
    let mut d = Dialog {
        headline: t!("Which drive should be set up for a Mac?", "Welches Laufwerk soll für den Mac formatiert werden?"),
        text: t!("Everything on it will be deleted.", "Alles, was darauf ist, wird gelöscht."),
        choices: (0..).zip(&disks).map(|(i, d)| (CHOICE + i, name(d), contents(d))).collect(),
        ..Dialog::default()
    };
    if silent > 0 {
        // Otherwise, somebody could take the only one in the list for the one that is missing.
        d.text += &format!("\n\n{}", not_answering());
        let (name, note) = look_again();
        d.choices.push((SETUP, name, note));
    }
    let chosen = d.show_in(&WINDOW);
    if chosen == SETUP {
        return true;
    }
    let Some(d) = disks.get((chosen - CHOICE) as usize).filter(|_| chosen >= CHOICE) else { return false };
    let title = name(d);
    match d.fitness {
        Fitness::Good => {}
        Fitness::Locked => {
            return tell(
                t!("{title} is write-protected", "{title} ist schreibgeschützt"),
                t!("Look for a small switch on the card or stick, then try again.", "An der Karte oder am Stick ist vielleicht ein kleiner Schalter. Den umlegen und es noch einmal versuchen."),
                try_again(),
                true,
            );
        }
        Fitness::Unsuitable => {
            return tell(
                t!("{title} cannot be set up", "{title} lässt sich nicht formatieren"),
                t!("It is too small, or it works in an unusual way.", "Es ist zu klein oder arbeitet auf eine ungewöhnliche Weise."),
                None,
                true,
            );
        }
    }
    let mut first = (Kind::HfsPlus, suggestion(d));
    let parts = loop {
        match ask_details(d, &first) {
            None => return false,
            Some(Wish::Whole(kind, label)) => break vec![Part { kind, label, size: 0 }],
            Some(Wish::Divided(kind, label)) => {
                match split::ask(d, kind, if label.is_empty() { "Mac" } else { &label }, &WINDOW) {
                    Answer::Parts(parts) => break parts,
                    Answer::Back => first = (kind, label),
                    Answer::Cancel => return false,
                }
            }
        }
    };
    if !confirm(d, &parts) {
        return false;
    }
    CURRENT.store(d.number, Ordering::Relaxed);
    let mut setup = Setup { disk: d.number, seen: d.seen.clone(), parts, force: false };
    loop {
        match work(&title, setup.clone()) {
            Ok(SetupEnd::InUse(n)) => match ask_about_files(&title, n) {
                None => return false,
                Some(force) => setup.force = force,
            },
            Ok(SetupEnd::Busy) => {
                let headline = t!("{title} is in use", "{title} wird noch verwendet");
                let text = t!(
                    "A program still uses something on it. Close all programs and Explorer windows that show it. Nothing was deleted.",
                    "Ein Programm verwendet noch etwas darauf. Bitte alle Programme und Explorer-Fenster schließen, die es anzeigen. Gelöscht wurde nichts.",
                );
                if !tell(headline, text, try_again(), true) {
                    return false;
                }
            }
            end => return show_end(&title, &setup, end),
        }
    }
}

/// Files on a Mac volume of the disk are open. Returns whether to go on without waiting for them.
fn ask_about_files(title: &str, n: usize) -> Option<bool> {
    let d = Dialog {
        headline: t!("{title} is in use", "{title} wird noch verwendet"),
        text: text::files_open(n) + " " + &t!("Nothing was deleted.", "Gelöscht wurde nichts."),
        choices: vec![
            (CHOICE, t!("Try again", "Noch einmal versuchen"), String::new()),
            (CHOICE + 1, t!("Erase anyway", "Trotzdem löschen"), t!("Programs lose access to the open files.", "Programme verlieren den Zugriff auf die geöffneten Dateien.")),
        ],
        warning: true,
        careful: true,
        ..Dialog::default()
    };
    match d.show_in(&WINDOW) {
        CHOICE => Some(false),
        n if n == CHOICE + 1 => Some(true),
        _ => None,
    }
}

/// The last question. The answer that changes nothing is the one that Enter gives.
fn confirm(d: &DiskEntry, parts: &[Part]) -> bool {
    question(d, parts).show_in(&WINDOW) == CHOICE
}

fn question(d: &DiskEntry, parts: &[Part]) -> Dialog {
    let title = name(d);
    let on_it = contents(d);
    let is_divided = parts.len() > 1;
    let mut text = if d.volumes.is_empty() {
        t!("All files on this drive are deleted. This cannot be undone.", "Alle Dateien auf diesem Laufwerk werden gelöscht. Das lässt sich nicht rückgängig machen.")
    } else {
        t!(
            "On this drive: {on_it}\n\nAll files on it are deleted. This cannot be undone.",
            "Auf diesem Laufwerk: {on_it}\n\nAlle Dateien darauf werden gelöscht. Das lässt sich nicht rückgängig machen.",
        )
    };
    if is_divided {
        let n = parts.len();
        text += &(t!("\n\nAfter that, it has these {n} parts:\n", "\n\nDanach hat es diese {n} Teile:\n") + &split::list(parts));
    }
    Dialog {
        headline: t!("Delete everything on {title}?", "Wirklich alles auf {title} löschen?"),
        text,
        choices: vec![(
            CHOICE,
            if is_divided {
                t!("Delete everything and divide the drive", "Alles löschen und das Laufwerk aufteilen")
            } else {
                t!("Delete everything and format for Mac", "Alles löschen und für den Mac formatieren")
            },
            String::new(),
        )],
        warning: true,
        careful: true,
        ..Dialog::default()
    }
}

/// Lets the service do it, and shows how far it is.
fn work(title: &str, setup: Setup) -> io::Result<SetupEnd> {
    let status = Arc::new(Counted::new(t!("Windows may ask for permission first.", "Windows fragt eventuell zuerst um Erlaubnis.")));
    let (finished, wait) = mpsc::channel();
    let s = status.clone();
    std::thread::spawn(move || {
        let problem = RefCell::new(None);
        let allow = |code: &str| {
            // The question of Windows belongs in front of this window.
            let end = Instant::now() + Duration::from_secs(3);
            while WINDOW.load(Ordering::Relaxed) == 0 && Instant::now() < end {
                std::thread::sleep(Duration::from_millis(20));
            }
            let result = tray::as_admin(&format!("allow {code}"), WINDOW.load(Ordering::Relaxed) as HWND);
            *problem.borrow_mut() = match &result {
                Ok(0) => None,
                Ok(code) => Some(io::Error::other(format!("it was not allowed (exit code {code})"))),
                // The user has said no.
                Err(e) if e.raw_os_error() == Some(ERROR_CANCELLED as i32) => None,
                Err(e) => Some(io::Error::other(e.to_string())),
            };
            matches!(result, Ok(0))
        };
        let mut is_first = true;
        let tell = |done: u64, all: u64| {
            if std::mem::take(&mut is_first) {
                s.say(t!("The drive is being erased and set up.", "Das Laufwerk wird gelöscht und eingerichtet."));
            }
            s.set(done, all);
            !s.is_unwanted()
        };
        let mut end = pipe::set_up(PIPE, setup, allow, tell);
        if let Err(e) = &end {
            crate::log!("the service did not finish setting up a drive: {e}");
            // Nobody knows how far it was. The table on the disk is the first thing that goes.
            if s.has_begun() {
                end = Ok(SetupEnd::Failed { message: e.to_string(), empty: true });
            }
        }
        if let Some(e) = problem.into_inner() {
            crate::log!("nobody could allow it: {e}");
            end = Ok(SetupEnd::Refused);
        }
        s.finish();
        let _ = finished.send(end);
    });
    let headline = t!("{title} is being set up", "{title} wird formatiert");
    let footer = t!("Do not unplug the drive until this is done.", "Das Laufwerk nicht abziehen, bis alles fertig ist.");
    dialog::show_work(&headline, &footer, &*status, &WINDOW);
    // Without a window, there is still a result.
    wait.recv().unwrap_or_else(|_| Err(io::ErrorKind::Other.into()))
}

/// Tells what came out. Returns whether the user wants to begin again.
fn show_end(title: &str, setup: &Setup, end: io::Result<SetupEnd>) -> bool {
    let deleted = |yes: bool| if yes { t!("What was on it is deleted.", "Was darauf war, ist gelöscht.") } else { t!("Nothing was deleted.", "Gelöscht wurde nichts.") };
    let could_not = || t!("{title} could not be set up", "{title} ließ sich nicht formatieren");
    let begin_again = || Some((t!("Begin again", "Noch einmal beginnen"), String::new()));
    match end {
        // The user has said no to Windows.
        Ok(SetupEnd::Denied | SetupEnd::Stopped(false)) => false,
        Ok(SetupEnd::Done(letters)) => {
            let (d, letters) = (ready(title, &setup.parts, &letters), letters.iter().flatten().collect::<Vec<_>>());
            let chosen = d.show_in(&WINDOW) - CHOICE;
            if chosen >= 0 && letters.len() > MOST_TO_OPEN {
                dialog::open("shell:MyComputerFolder");
            } else if let Some(l) = letters.get(chosen as usize).filter(|_| chosen >= 0) {
                dialog::open(&format!("{l}:\\"));
            }
            false
        }
        Ok(SetupEnd::Stopped(true)) => tell(
            t!("{title} is empty now", "{title} ist jetzt leer"),
            t!(
                "Setting it up was stopped. Before anybody can use it again, it has to be formatted.",
                "Das Formatieren wurde angehalten. Bevor jemand das Laufwerk wieder verwenden kann, muss es formatiert werden.",
            ),
            begin_again(),
            false,
        ),
        Ok(SetupEnd::Changed) => tell(
            t!("There is something else on the drive now", "Auf dem Laufwerk ist jetzt etwas anderes"),
            t!("Maybe there is another card in the reader. Nothing was deleted.", "Vielleicht steckt eine andere Karte im Leser. Gelöscht wurde nichts."),
            begin_again(),
            true,
        ),
        Ok(SetupEnd::Forgetful) => tell(
            t!("{title} does not work properly", "{title} funktioniert nicht richtig"),
            t!(
                "It does not keep what is written to it. Some sticks and cards claim to have more space than they have. Do not store anything important on it. Old files may still be on it, so do not give it away.",
                "Es behält nicht, was darauf geschrieben wird. Manche Sticks und Karten geben mehr Speicherplatz an, als sie haben. Bitte nichts Wichtiges darauf speichern. Alte Dateien sind vielleicht noch darauf, also nicht weitergeben.",
            ),
            None,
            true,
        ),
        Ok(SetupEnd::Unknown) => tell(t!("The drive is no longer connected", "Das Laufwerk ist nicht mehr angeschlossen"), deleted(false), begin_again(), true),
        Ok(SetupEnd::Failed { empty, .. }) => tell(
            could_not(),
            t!(
                "There was an error. Try another USB port. If that does not help, the drive may be failing. ",
                "Es gab einen Fehler. Einen anderen USB-Anschluss versuchen. Hilft das nicht, ist das Laufwerk vielleicht defekt. ",
            ) + &deleted(empty),
            begin_again(),
            true,
        ),
        Ok(SetupEnd::Refused | SetupEnd::InUse(_) | SetupEnd::Busy) => {
            tell(could_not(), t!("Windows did not allow it, or the drive cannot be written to. ", "Windows hat es nicht erlaubt, oder das Laufwerk lässt sich nicht beschreiben. ") + &deleted(false), begin_again(), true)
        }
        Err(e) => {
            crate::log!("a drive could not be set up: {e}");
            tell(could_not(), text::no_service(), None, true)
        }
    }
}

/// The name of a new part, with its letter if it is open.
pub fn name_of(p: &Part, letter: Option<char>) -> String {
    letter.map_or(p.label.clone(), |l| format!("{} ({l}:)", p.label))
}

/// What is there after everything went well. The choices are those parts that have a letter, in their order.
fn ready(title: &str, parts: &[Part], letters: &[Option<char>]) -> Dialog {
    let names: Vec<(String, bool)> = parts.iter().zip(letters).map(|(p, l)| (name_of(p, *l), l.is_some())).collect();
    let eject = || t!("Always eject the drive before you unplug it.", "Das Laufwerk vor dem Abziehen immer auswerfen.");
    let experimental = || {
        t!(
            "Writing to APFS in Windows is still experimental, so keep a copy of all files somewhere else. ",
            "In Windows ist das Schreiben auf APFS noch experimentell, also von allen Dateien woanders eine Kopie behalten. ",
        )
    };
    let has_apfs = parts.iter().any(|p| p.kind == Kind::Apfs);
    let mut d = Dialog { is_over: true, ..Dialog::default() };
    if let [(name, is_open)] = &names[..] {
        d.headline = if *is_open { t!("{name} is ready", "{name} ist fertig") } else { t!("{name} is set up", "{name} ist eingerichtet") };
        d.text = if !is_open {
            t!(
                "A Mac can use it now. HFS Drive could not open it yet. Unplug it and connect it again.",
                "Ein Mac kann es jetzt verwenden. HFS Drive konnte es noch nicht öffnen. Bitte einmal abziehen und wieder anschließen.",
            )
        } else if has_apfs {
            t!(
                "Files can be copied to it now, and every Mac with macOS 10.13 or later can use it. Other PCs with Windows need HFS Drive for it. ",
                "Dateien lassen sich jetzt darauf kopieren, und jeder Mac ab macOS 10.13 kann es verwenden. Andere Windows-PCs brauchen dafür HFS Drive. ",
            ) + &experimental() + &eject()
        } else {
            t!(
                "Files can be copied to it now, and every Mac can use it. Other PCs with Windows need HFS Drive for it. ",
                "Dateien lassen sich jetzt darauf kopieren, und jeder Mac kann es verwenden. Andere Windows-PCs brauchen dafür HFS Drive. ",
            ) + &eject()
        };
        if *is_open {
            d.choices.push((CHOICE, t!("Open", "Öffnen"), t!("Shows the drive in the Explorer.", "Zeigt das Laufwerk im Explorer.")));
        }
        return d;
    }
    d.headline = t!("{title} is ready", "{title} ist fertig");
    d.text = if names.iter().all(|n| n.1) {
        t!("Files can be copied to all parts now.", "Dateien lassen sich jetzt auf alle Teile kopieren.")
    } else {
        t!(
            "Not every part has a drive letter yet. Unplug the drive and connect it again.",
            "Noch nicht jeder Teil hat einen Laufwerksbuchstaben. Das Laufwerk einmal abziehen und wieder anschließen.",
        )
    } + "\n\n";
    if parts.iter().any(|p| p.kind == Kind::ExFat) {
        d.text += &t!("Every PC with Windows and every Mac can use exFAT. ", "exFAT kann jeder Windows-PC und jeder Mac verwenden. ");
    }
    if parts.iter().any(|p| p.kind != Kind::ExFat) {
        d.text += &t!("For HFS+ and APFS, other PCs with Windows need HFS Drive. ", "Für HFS+ und APFS brauchen andere Windows-PCs HFS Drive. ");
    }
    if has_apfs {
        d.text += &experimental();
    }
    d.text += &eject();
    let open: Vec<_> = names.iter().zip(parts).filter(|(n, _)| n.1).collect();
    if open.len() > MOST_TO_OPEN {
        let all = open.iter().map(|((name, _), _)| name.as_str()).collect::<Vec<_>>().join(", ");
        d.text = format!("{all}\n\n{}", d.text);
        d.choices = vec![(CHOICE, t!("Show all drives", "Alle Laufwerke anzeigen"), t!("Opens “This PC” in the Explorer.", "Öffnet „Dieser PC“ im Explorer."))];
    } else {
        d.choices = (CHOICE..).zip(open).map(|(id, ((name, _), p))| (id, t!("Open {name}", "{name} öffnen"), split::summary(p))).collect();
    }
    d
}

// ---- name and format ----

const ICON: i32 = 10;
const HEADLINE: i32 = 11;
const TEXT: i32 = 12;
const INPUT: i32 = 13;
const MESSAGE: i32 = 14;
const DIVIDE: i32 = 15;
const FORMATS: [(i32, Kind); 2] = [(20, Kind::HfsPlus), (21, Kind::Apfs)];

const SIZE: [i16; 2] = [262, 196];
const BUTTONS: i16 = 170;

/// What the user has decided about the disk.
enum Wish {
    /// All of it for one volume.
    Whole(Kind, String),
    /// Several parts. What was chosen so far is for the first one.
    Divided(Kind, String),
}

struct Form {
    look: Look,
    first: (Kind, String),
    icons: [HICON; 2],
    answer: RefCell<Option<Wish>>,
}

/// The name that a drive has now, if it can stay.
fn suggestion(d: &DiskEntry) -> String {
    match &d.volumes[..] {
        [(_, label)] if label.chars().count() <= 30 && what_is_wrong(Kind::Apfs, label).is_none() && what_is_wrong(Kind::HfsPlus, label).is_none() => label.trim().into(),
        _ => "Mac".into(),
    }
}

/// Why a name is not possible. It is empty if there is no name yet.
pub fn what_is_wrong(kind: Kind, label: &str) -> Option<String> {
    let label: Vec<u16> = label.trim().encode_utf16().collect();
    match check_label(kind, &label) {
        Ok(()) => None,
        Err(_) if label.is_empty() => Some(String::new()),
        Err(Error::NameTooLong) if kind == Kind::ExFat => {
            Some(t!("With exFAT, a name can have 11 characters at most.", "Bei exFAT darf der Name höchstens 11 Zeichen haben."))
        }
        Err(Error::NameTooLong) => Some(t!("The name is too long.", "Der Name ist zu lang.")),
        Err(_) if label.iter().any(|&c| c == u16::from(b'/') || c == u16::from(b':')) => {
            Some(t!("A slash or a colon is not possible.", "Schrägstrich und Doppelpunkt sind nicht möglich."))
        }
        Err(_) if kind == Kind::ExFat => {
            Some(t!("With exFAT, these are not possible: \\ * ? \" < > |", "Bei exFAT sind diese Zeichen nicht möglich: \\ * ? \" < > |"))
        }
        Err(_) => Some(t!("Not every Mac accepts this name.", "Diesen Namen akzeptiert nicht jeder Mac.")),
    }
}

/// Asks for the format and the name, or whether the disk should be divided.
fn ask_details(d: &DiskEntry, first: &(Kind, String)) -> Option<Wish> {
    let mut t = Template::new(text::NAME, SIZE);
    let (left, width) = (38, SIZE[0] - 48);
    let title = name(d);
    t.add(STATIC, ICON, [10, 10, 21, 20], SS_ICON, "");
    t.add(STATIC, HEADLINE, [left, 9, width, 14], SS_NOPREFIX, &t!("Format for Mac", "Für den Mac formatieren"));
    t.add(STATIC, TEXT, [left, 27, width, 18], SS_NOPREFIX, &format!("{title}\n{}", contents_in_short(d)));
    t.add(STATIC, -1, [left, 52, width, 9], 0, &t!("&Name:", "&Name:"));
    t.add(EDIT, INPUT, [left, 62, width, 14], WS_TABSTOP | WS_GROUP | ES_AUTOHSCROLL as u32, "");
    t.add(STATIC, MESSAGE, [left, 79, width, 9], SS_NOPREFIX, "");
    let formats = [
        (
            t!("&Mac OS Extended (HFS+), recommended", "&Mac OS Extended (HFS+), empfohlen"),
            t!("For every Mac. HFS Drive can read and write it.", "Für jeden Mac. HFS Drive kann es lesen und beschreiben."),
        ),
        (
            t!("&APFS", "&APFS"),
            t!("For macOS 10.13 or later. Writing in Windows is still experimental.", "Ab macOS 10.13. Schreiben ist in Windows noch experimentell."),
        ),
    ];
    for (i, ((id, _), (name, note))) in FORMATS.iter().zip(formats).enumerate() {
        let top = 94 + 34 * i as i16;
        let first = if i == 0 { WS_GROUP | WS_TABSTOP } else { 0 };
        t.add(BUTTON, *id, [left, top, width, 11], first | BS_AUTORADIOBUTTON as u32, &name);
        t.add(STATIC, -1, [left + 11, top + 12, width - 11, 18], SS_NOPREFIX, &note);
    }
    let button = |n: i16| [SIZE[0] - 10 - n * 60, BUTTONS + 6, 54, 14];
    if split::is_possible(d) {
        t.add(BUTTON, DIVIDE, [10, BUTTONS + 6, 60, 14], WS_TABSTOP | WS_GROUP | BS_PUSHBUTTON as u32, &t!("&Divide …", "Auf&teilen …"));
    }
    t.add(BUTTON, IDOK, button(2), WS_TABSTOP | WS_GROUP | BS_DEFPUSHBUTTON as u32, &t!("&Continue", "&Weiter"));
    t.add(BUTTON, IDCANCEL, button(1), WS_TABSTOP | BS_PUSHBUTTON as u32, &t!("Cancel", "Abbrechen"));
    let icons = [false, true].map(dialog::program_icon);
    // Nothing is ever locked here, so there is no input field with grey text.
    let form = Form { look: Look::new(HEADLINE, MESSAGE, 0, BUTTONS), first: first.clone(), icons, answer: RefCell::new(None) };
    t.show(Some(on_event), &raw const form as isize);
    WINDOW.store(0, Ordering::Relaxed);
    icons.iter().for_each(|i| _ = unsafe { DestroyIcon(*i) });
    form.answer.into_inner()
}

/// What is chosen in the window at the moment.
unsafe fn details(h: HWND) -> (Kind, String) {
    let mut b = [0u16; LONGEST + 1];
    unsafe { GetDlgItemTextW(h, INPUT, b.as_mut_ptr(), b.len() as i32) };
    let chosen = FORMATS.iter().find(|(id, _)| unsafe { IsDlgButtonChecked(h, *id) } == BST_CHECKED);
    (chosen.map_or(Kind::HfsPlus, |f| f.1), win::text(&b).trim().into())
}

unsafe extern "system" fn on_event(h: HWND, event: u32, w: WPARAM, l: LPARAM) -> isize {
    unsafe {
        let Some(form) = window::about::<Form>(h, event, l) else { return 0 };
        if let Some(r) = form.look.on_event(h, event, w, l) {
            return r;
        }
        let check = || {
            let (kind, label) = details(h);
            let wrong = what_is_wrong(kind, &label);
            form.look.say(h, wrong.as_deref().unwrap_or_default(), true);
            EnableWindow(GetDlgItem(h, IDOK), wrong.is_none().into());
        };
        match event {
            WM_INITDIALOG => {
                WINDOW.store(h as usize, Ordering::Relaxed);
                SendMessageW(h, WM_SETICON, ICON_SMALL as usize, form.icons[0] as isize);
                SendDlgItemMessageW(h, ICON, STM_SETICON, form.icons[1] as usize, 0);
                form.look.begin(h);
                SendDlgItemMessageW(h, INPUT, EM_LIMITTEXT, LONGEST, 0);
                let format = FORMATS.iter().find(|f| f.1 == form.first.0).unwrap_or(&FORMATS[0]);
                CheckRadioButton(h, FORMATS[0].0, FORMATS[1].0, format.0);
                SetDlgItemTextW(h, INPUT, wide(&form.first.1).as_ptr());
                SendDlgItemMessageW(h, INPUT, EM_SETSEL, 0, -1);
                SetForegroundWindow(h);
                SetFocus(GetDlgItem(h, INPUT));
                // The focus is already where it belongs.
                return 0;
            }
            WM_COMMAND => match ((w & 0xFFFF) as i32, (w >> 16) as u32) {
                (IDOK, _) => {
                    let (kind, label) = details(h);
                    if what_is_wrong(kind, &label).is_none() {
                        form.answer.replace(Some(Wish::Whole(kind, label)));
                        EndDialog(h, 1);
                    }
                }
                (DIVIDE, _) => {
                    let (kind, label) = details(h);
                    form.answer.replace(Some(Wish::Divided(kind, label)));
                    EndDialog(h, 1);
                }
                (IDCANCEL, _) => _ = EndDialog(h, 0),
                (INPUT, EN_CHANGE) => check(),
                (id, BN_CLICKED) if FORMATS.iter().any(|f| f.0 == id) => check(),
                _ => return 0,
            },
            _ => return 0,
        }
        1
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn disk(volumes: &[(Option<char>, &str)]) -> DiskEntry {
        let volumes = volumes.iter().map(|(l, n)| (*l, n.to_string())).collect();
        DiskEntry { number: 3, name: "Samsung Flash Drive".into(), size: 128_320_801_792, seen: String::new(), fitness: Fitness::Good, volumes }
    }

    #[test]
    fn a_drive_can_be_recognized() {
        assert!(name(&disk(&[])).starts_with("Samsung Flash Drive (1"));
        assert_eq!(contents(&disk(&[(Some('E'), "Fotos"), (None, "Alt")])), "Fotos (E:), Alt");
        assert!(!contents(&disk(&[])).is_empty() && contents(&disk(&[(Some('F'), " ")])).ends_with("(F:)"));
        assert!(!name(&DiskEntry { name: String::new(), ..disk(&[]) }).starts_with(' '));
        let many = [(Some('E'), "A"), (Some('F'), "B"), (None, "C"), (Some('G'), "D"), (Some('H'), "Letzter")];
        let (four, five) = (contents_in_short(&disk(&many[..4])), contents_in_short(&disk(&many)));
        assert!(four == contents(&disk(&many[..4])) && five.starts_with("A (E:), B (F:), C ") && five.contains('2') && !five.contains("Letzter"), "{five}");
        assert!(question(&disk(&many), &[]).text.contains("Letzter (H:)"));
    }

    #[test]
    fn names_are_suggested_and_checked() {
        assert_eq!(suggestion(&disk(&[(Some('E'), "Fotos")])), "Fotos");
        for other in [&[][..], &[(None, "")], &[(None, "a:b")], &[(None, "a"), (None, "b")], &[(None, "Ein Name, der viel zu lang für ein Laufwerk ist")]] {
            assert_eq!(suggestion(&disk(other)), "Mac");
        }
        for kind in [Kind::HfsPlus, Kind::Apfs, Kind::ExFat] {
            assert!(what_is_wrong(kind, " Größe 1 ").is_none() && what_is_wrong(kind, "  ") == Some(String::new()));
            let all = ["a/b", "日".repeat(300).as_str()].map(|n| what_is_wrong(kind, n).unwrap());
            assert!(all.iter().all(|t| t.ends_with('.')) && all[0] != all[1]);
        }
        assert!(what_is_wrong(Kind::ExFat, "a|b").unwrap().contains('|') && what_is_wrong(Kind::HfsPlus, "a|b").is_none());
        assert!(what_is_wrong(Kind::ExFat, "Zwölf Zeichen").unwrap().contains("11"));
    }

    #[test]
    fn the_last_question_and_the_result_name_every_part() {
        let part = |kind, label: &str| Part { kind, label: label.into(), size: 60 << 30 };
        let (mac, windows, new) = (part(Kind::HfsPlus, "Mac"), part(Kind::ExFat, "Windows"), part(Kind::Apfs, "Neu"));
        let d = disk(&[(Some('E'), "Fotos")]);
        let one = question(&d, std::slice::from_ref(&mac));
        let both = question(&d, &[mac.clone(), windows.clone()]);
        assert!(one.careful && both.careful && one.warning && both.warning && one.choices != both.choices);
        assert!(["Mac: 60", "Windows: 60", "Fotos (E:)"].iter().all(|t| both.text.contains(t)) && !one.text.contains("Mac: 60"), "{}", both.text);

        let numbers = |d: &Dialog| d.choices.iter().map(|c| c.0).collect::<Vec<_>>();
        let open = ready("Stick", std::slice::from_ref(&mac), &[Some('E')]);
        let closed = ready("Stick", std::slice::from_ref(&mac), &[None]);
        assert!(open.headline.contains("Mac (E:)") && numbers(&open) == [CHOICE] && numbers(&closed).is_empty() && open.text != closed.text);
        assert_ne!(ready("Stick", std::slice::from_ref(&new), &[Some('E')]).text, open.text);
        let all = ready("Stick", &[mac.clone(), windows.clone()], &[Some('E'), Some('F')]);
        assert!(all.headline.contains("Stick") && numbers(&all) == [CHOICE, CHOICE + 1] && all.choices[1].1.contains("Windows (F:)"));
        // The numbers of the choices stand for the letters that are there.
        let some = ready("Stick", &[mac.clone(), windows.clone(), new.clone()], &[None, Some('F'), Some('G')]);
        assert!(numbers(&some) == [CHOICE, CHOICE + 1] && some.choices[0].1.contains("Windows (F:)") && some.text != all.text);

        // Many of them get neither a line nor a choice of their own, but all are there.
        let (many, letters): (Vec<Part>, Vec<Option<char>>) = ('D'..='Z').map(|l| (part(Kind::ExFat, &format!("Teil {l}")), Some(l))).unzip();
        let (before, after) = (question(&d, &many), ready("Stick", &many, &letters));
        assert!(('D'..='Z').all(|l| before.text.contains(&format!("Teil {l} (60")) && after.text.contains(&format!("Teil {l} ({l}:)"))), "{} {}", before.text, after.text);
        assert!(before.text.lines().count() < 8 && before.text.contains("23") && numbers(&after) == [CHOICE]);
        // With only a few letters, everything that is there can be opened.
        assert_eq!(numbers(&ready("Stick", &many, &[&letters[..4], &[None; 19]].concat())).len(), 4);
    }
}
