//! The windows around erasing a drive and setting it up for a Mac: which one, how, whether that is really meant, how far it is, and
//! what came out. They run in a thread of their own, so that the symbol next to the clock can still be used. The work is done by
//! the service, and Windows asks for an administrator first.

use crate::dialog::{self, CHOICE, Counted, Dialog, SETUP};
use crate::protocol::{DiskEntry, Entry, Fitness, PIPE, Setup, SetupEnd};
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
    let one = |(letter, label): &(Option<char>, String)| {
        let label = if label.trim().is_empty() { t!("without a name", "ohne Namen") } else { label.clone() };
        letter.map_or(label.clone(), |l| format!("{label} ({l}:)"))
    };
    let all: Vec<String> = d.volumes.iter().map(one).collect();
    if all.is_empty() { t!("Windows cannot show anything on it.", "Windows kann darauf nichts anzeigen.") } else { all.join(", ") }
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
    let Some((kind, label)) = ask_details(d) else { return false };
    if !confirm(d) {
        return false;
    }
    CURRENT.store(d.number, Ordering::Relaxed);
    let mut setup = Setup { disk: d.number, seen: d.seen.clone(), kind, label, force: false };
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
fn confirm(d: &DiskEntry) -> bool {
    let title = name(d);
    let on_it = contents(d);
    let q = Dialog {
        headline: t!("Delete everything on {title}?", "Wirklich alles auf {title} löschen?"),
        text: if d.volumes.is_empty() {
            t!("All files on this drive are deleted. This cannot be undone.", "Alle Dateien auf diesem Laufwerk werden gelöscht. Das lässt sich nicht rückgängig machen.")
        } else {
            t!(
                "On this drive: {on_it}\n\nAll files on it are deleted. This cannot be undone.",
                "Auf diesem Laufwerk: {on_it}\n\nAlle Dateien darauf werden gelöscht. Das lässt sich nicht rückgängig machen.",
            )
        },
        choices: vec![(
            CHOICE,
            t!("Delete everything and format for Mac", "Alles löschen und für den Mac formatieren"),
            String::new(),
        )],
        warning: true,
        careful: true,
        ..Dialog::default()
    };
    q.show_in(&WINDOW) == CHOICE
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
        Ok(SetupEnd::Done(key)) => {
            let find = |key: String| pipe::list(PIPE).ok()?.entries.into_iter().find(|e| e.key == key && e.letter.is_some());
            match key.and_then(find) {
                Some(e) => show_ready(&e),
                None => {
                    let label = &setup.label;
                    let text = t!(
                        "A Mac can use it now. HFS Drive could not open it yet. Unplug it and connect it again.",
                        "Ein Mac kann es jetzt verwenden. HFS Drive konnte es noch nicht öffnen. Bitte einmal abziehen und wieder anschließen.",
                    );
                    tell(t!("{label} is set up", "{label} ist eingerichtet"), text, None, false);
                }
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

fn show_ready(e: &Entry) {
    let name = text::name(e);
    let d = Dialog {
        headline: t!("{name} is ready", "{name} ist fertig"),
        text: if e.apfs {
            t!(
                "Files can be copied to it now, and every Mac with macOS 10.13 or later can use it. Other PCs with Windows need HFS Drive for it. Writing to APFS in Windows is still experimental, so keep a copy of all files somewhere else. Always eject the drive before you unplug it.",
                "Dateien lassen sich jetzt darauf kopieren, und jeder Mac ab macOS 10.13 kann es verwenden. Andere Windows-PCs brauchen dafür HFS Drive. In Windows ist das Schreiben auf APFS noch experimentell, also von allen Dateien woanders eine Kopie behalten. Das Laufwerk vor dem Abziehen immer auswerfen.",
            )
        } else {
            t!(
                "Files can be copied to it now, and every Mac can use it. Other PCs with Windows need HFS Drive for it. Always eject the drive before you unplug it.",
                "Dateien lassen sich jetzt darauf kopieren, und jeder Mac kann es verwenden. Andere Windows-PCs brauchen dafür HFS Drive. Das Laufwerk vor dem Abziehen immer auswerfen.",
            )
        },
        choices: vec![(CHOICE, t!("Open", "Öffnen"), t!("Shows the drive in the Explorer.", "Zeigt das Laufwerk im Explorer."))],
        is_over: true,
        ..Dialog::default()
    };
    if d.show_in(&WINDOW) == CHOICE && let Some(l) = e.letter {
        dialog::open(&format!("{l}:\\"));
    }
}

// ---- name and format ----

const ICON: i32 = 10;
const HEADLINE: i32 = 11;
const TEXT: i32 = 12;
const INPUT: i32 = 13;
const MESSAGE: i32 = 14;
const FORMATS: [(i32, Kind); 2] = [(20, Kind::HfsPlus), (21, Kind::Apfs)];

const SIZE: [i16; 2] = [262, 196];
const BUTTONS: i16 = 170;

struct Form {
    look: Look,
    label: String,
    icons: [HICON; 2],
    answer: RefCell<Option<(Kind, String)>>,
}

/// The name that a drive has now, if it can stay.
fn suggestion(d: &DiskEntry) -> String {
    match &d.volumes[..] {
        [(_, label)] if label.chars().count() <= 30 && what_is_wrong(Kind::Apfs, label).is_none() && what_is_wrong(Kind::HfsPlus, label).is_none() => label.trim().into(),
        _ => "Mac".into(),
    }
}

/// Why a Mac would not accept a name.
fn what_is_wrong(kind: Kind, label: &str) -> Option<String> {
    let label: Vec<u16> = label.trim().encode_utf16().collect();
    match check_label(kind, &label) {
        Ok(()) => None,
        Err(_) if label.is_empty() => Some(String::new()),
        Err(Error::NameTooLong) => Some(t!("The name is too long.", "Der Name ist zu lang.")),
        Err(_) if label.iter().any(|&c| c == u16::from(b'/') || c == u16::from(b':')) => {
            Some(t!("A slash or a colon is not possible.", "Schrägstrich und Doppelpunkt sind nicht möglich."))
        }
        Err(_) => Some(t!("Not every Mac accepts this name.", "Diesen Namen akzeptiert nicht jeder Mac.")),
    }
}

/// Asks for the format and the name.
fn ask_details(d: &DiskEntry) -> Option<(Kind, String)> {
    let mut t = Template::new(text::NAME, SIZE);
    let (left, width) = (38, SIZE[0] - 48);
    let title = name(d);
    t.add(STATIC, ICON, [10, 10, 21, 20], SS_ICON, "");
    t.add(STATIC, HEADLINE, [left, 9, width, 14], SS_NOPREFIX, &t!("Format for Mac", "Für den Mac formatieren"));
    t.add(STATIC, TEXT, [left, 27, width, 18], SS_NOPREFIX, &format!("{title}\n{}", contents(d)));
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
    t.add(BUTTON, IDOK, button(2), WS_TABSTOP | WS_GROUP | BS_DEFPUSHBUTTON as u32, &t!("&Continue", "&Weiter"));
    t.add(BUTTON, IDCANCEL, button(1), WS_TABSTOP | BS_PUSHBUTTON as u32, &t!("Cancel", "Abbrechen"));
    let icons = [false, true].map(dialog::program_icon);
    // Nothing is ever locked here, so there is no input field with grey text.
    let form = Form { look: Look::new(HEADLINE, MESSAGE, 0, BUTTONS), label: suggestion(d), icons, answer: RefCell::new(None) };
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
                CheckRadioButton(h, FORMATS[0].0, FORMATS[1].0, FORMATS[0].0);
                SetDlgItemTextW(h, INPUT, wide(&form.label).as_ptr());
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
                        form.answer.replace(Some((kind, label)));
                        EndDialog(h, 1);
                    }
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
    }

    #[test]
    fn names_are_suggested_and_checked() {
        assert_eq!(suggestion(&disk(&[(Some('E'), "Fotos")])), "Fotos");
        for other in [&[][..], &[(None, "")], &[(None, "a:b")], &[(None, "a"), (None, "b")], &[(None, "Ein Name, der viel zu lang für ein Laufwerk ist")]] {
            assert_eq!(suggestion(&disk(other)), "Mac");
        }
        for kind in [Kind::HfsPlus, Kind::Apfs] {
            assert!(what_is_wrong(kind, " Größe 1 ").is_none() && what_is_wrong(kind, "  ") == Some(String::new()));
            let all = ["a/b", "日".repeat(300).as_str()].map(|n| what_is_wrong(kind, n).unwrap());
            assert!(all.iter().all(|t| t.ends_with('.')) && all[0] != all[1]);
        }
    }
}
