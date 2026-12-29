//! The windows around looking for errors on a volume: how far it is, and what was found. They run in a thread of their own,
//! so that the symbol next to the clock can still be used. The work is done where the volume is open.
//!
//! The drive is asked about its hardware first. If it is about to fail, reading everything could be the end of it, so then the
//! user has to decide whether to go on.

use crate::dialog::{self, CHOICE, Counted, Dialog};
use crate::health::Health;
use crate::manager::Manager;
use crate::protocol::{CheckEnd, Entry, PIPE, State};
use crate::{log, pipe, save, t, text};
use hfsplus::check::{Problem, Report};
use hfsplus::volume::ReadOnly;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// One after the other is enough.
static RUNNING: AtomicBool = AtomicBool::new(false);
/// The key of the volume that is being checked, or whose result somebody is looking at.
static CURRENT: Mutex<Option<String>> = Mutex::new(None);
/// The window about it.
static WINDOW: AtomicUsize = AtomicUsize::new(0);
/// Most drives are done sooner, and then nobody has to see how far it is.
const QUICK: Duration = Duration::from_millis(1200);

/// Whether there is a window about this volume anyway. Then it does not need a message as well if it turns out to be damaged.
pub fn is_about(key: &str) -> bool {
    CURRENT.lock().unwrap_or_else(|e| e.into_inner()).as_deref() == Some(key)
}

/// What a drive says about its hardware, which can also be nothing. `None` stands for an image, or if nobody could be asked.
type Hardware = Option<Option<Health>>;

fn is_bad(hardware: Hardware) -> bool {
    hardware.flatten().is_some_and(|h| h.is_bad())
}

/// Looks for errors on a volume, or puts the window about it in front. If it is not open, only the hardware can be checked.
pub fn start(e: &Entry, images: Arc<Manager>) {
    if RUNNING.swap(true, Ordering::Relaxed) {
        return dialog::show_again(&WINDOW);
    }
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = None;
            RUNNING.store(false, Ordering::Relaxed);
        }
    }
    let e = e.clone();
    *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some(e.key.clone());
    std::thread::spawn(move || {
        let next = {
            let _done = Done;
            let (mut next, mut is_warned) = (Next::Again, false);
            while next == Next::Again {
                next = match work(&e, images.clone(), is_warned) {
                    Some(Ok((hardware, Some(end)))) => show_end(&e, &end, hardware),
                    Some(Ok((hardware, None))) => {
                        is_warned = true;
                        show_hardware(&e, hardware)
                    }
                    Some(Err(_)) => {
                        let headline = t!("That did not work", "Das hat nicht geklappt");
                        Dialog { headline, text: text::no_service(), warning: true, is_over: true, ..Dialog::default() }.show_in(&WINDOW);
                        Next::Nothing
                    }
                    None => Next::Nothing,
                };
            }
            next
        };
        // This has a window of its own.
        if next == Next::Copy {
            save::start(&e);
        }
    });
}

/// What the user wants after seeing the result.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Next {
    Nothing,
    Copy,
    Again,
}

/// Runs the check and shows how far it is if that takes longer. Nothing if the user has stopped it, and an error if the service
/// does not answer. Without an end, only the hardware was checked: because of what it says, unless the user knows that already,
/// or because the volume is not open.
fn work(e: &Entry, images: Arc<Manager>, is_warned: bool) -> Option<io::Result<(Hardware, Option<CheckEnd>)>> {
    let status = Arc::new(Counted::new(if e.image {
        String::new()
    } else {
        t!("The drive is being asked about the state of its hardware.", "Das Laufwerk wird nach dem Zustand seiner Hardware gefragt.")
    }));
    let (finished, wait) = mpsc::channel();
    let (key, is_image, is_open, s) = (e.key.clone(), e.image, matches!(e.state, State::Ready(_)), status.clone());
    std::thread::spawn(move || {
        let ask = || -> io::Result<(Hardware, Option<CheckEnd>)> {
            let hardware = if is_image { None } else { pipe::health(PIPE, &key).map(Some).or_else(|e| if is_open { Ok(None) } else { Err(e) })? };
            if !is_open || !is_warned && is_bad(hardware) {
                return Ok((hardware, if s.is_unwanted() { Some(CheckEnd::Stopped) } else { None }));
            }
            s.say(t!(
                "The list of all files and the used space are being compared.",
                "Die Liste aller Dateien und der belegte Platz werden verglichen.",
            ));
            let tell = |done, all| {
                s.set(done, all);
                !s.is_unwanted()
            };
            Ok((hardware, Some(if is_image { images.check(&key, tell) } else { pipe::check(PIPE, &key, tell)? })))
        };
        let end = ask();
        if let Err(e) = &end {
            log!("the service did not finish a check: {e}");
        }
        s.finish();
        let _ = finished.send(end);
    });
    let end = match wait.recv_timeout(QUICK) {
        Err(RecvTimeoutError::Timeout) => {
            let name = text::name(e);
            let footer = t!("Nothing is changed, and the drive can still be used.", "Dabei wird nichts geändert, und das Laufwerk lässt sich weiter verwenden.");
            dialog::show_work(&t!("{name} is being checked", "{name} wird geprüft"), &footer, &*status, &WINDOW);
            // Without a window, there is still a result.
            wait.recv().ok()?
        }
        end => end.ok()?,
    };
    Some(end).filter(|end| !matches!(end, Ok((_, Some(CheckEnd::Stopped)))))
}

// ---- the hardware ----

/// What a drive says about its hardware, in whole sentences.
pub fn about_hardware(health: Option<Health>) -> String {
    let Some(h) = health else {
        return t!(
            "The drive does not report the state of its hardware. That is normal for USB sticks and memory cards.",
            "Das Laufwerk meldet nicht, in welchem Zustand seine Hardware ist. Bei USB-Sticks und Speicherkarten ist das normal.",
        );
    };
    let mut out = String::new();
    let mut say = |is_true: bool, text: &dyn Fn(String) -> String| {
        if is_true {
            let who = if out.is_empty() { t!("The drive", "Das Laufwerk") } else { t!(" It", " Es") };
            out += &text(who);
        }
    };
    let [unreadable, replaced, errors] = [h.unreadable, h.replaced, h.errors].map(text::number);
    say(h.is_failing, &|who| t!("{who} reports that it is going to fail soon.", "{who} meldet, dass es bald ausfällt."));
    say(h.unreadable == 1, &|who| t!("{who} cannot read one place any more.", "{who} kann eine Stelle nicht mehr lesen."));
    say(h.unreadable > 1, &|who| t!("{who} cannot read {unreadable} places any more.", "{who} kann {unreadable} Stellen nicht mehr lesen."));
    say(h.replaced == 1, &|who| t!("{who} has replaced one bad place with a spare one.", "{who} hat eine defekte Stelle durch eine Reserve ersetzt."));
    say(h.replaced > 1, &|who| t!("{who} has replaced {replaced} bad places with spare ones.", "{who} hat {replaced} defekte Stellen durch Reserven ersetzt."));
    say(h.errors == 1, &|who| t!("{who} has failed once to read or write something.", "{who} konnte bisher einmal etwas nicht lesen oder schreiben."));
    say(h.errors > 1, &|who| t!("{who} has failed {errors} times to read or write something.", "{who} konnte bisher {errors}-mal etwas nicht lesen oder schreiben."));
    say(h.used.is_some_and(|u| u >= 100), &|who| t!("{who} has reached the life span that the manufacturer expects.", "{who} hat die Lebensdauer erreicht, die der Hersteller erwartet."));
    say(h.is_too_hot, &|who| t!("{who} is too hot at the moment.", "{who} ist gerade zu heiß."));
    if out.is_empty() {
        out = t!("The drive reports no problems with its hardware.", "Das Laufwerk meldet keine Probleme mit seiner Hardware.");
    } else if !h.is_bad() && (h.replaced > 0 || h.errors > 0) {
        // Many drives go on for years with a few of them.
        out += &t!(" If this number keeps growing, the drive is probably going to fail.", " Wird diese Zahl immer größer, geht das Laufwerk wahrscheinlich bald kaputt.");
    }
    let hours = h.hours.map(|h| (h, text::number(h)));
    let figures = [
        h.temperature.map(|t| format!("{t} °C")),
        hours.map(|(h, n)| if h == 1 { t!("1 hour in use", "1 Betriebsstunde") } else { t!("{n} hours in use", "{n} Betriebsstunden") }),
        h.used.map(|u| t!("{u} % of its life span used", "{u} % der Lebensdauer verbraucht")),
    ];
    let figures: Vec<String> = figures.into_iter().flatten().collect();
    if figures.is_empty() { out } else { format!("{out}\n{}", figures.join(", ")) }
}

/// The headline if the hardware is bad.
fn bad_hardware(e: &Entry, h: Health) -> String {
    let name = text::name(e);
    if h.is_failing {
        t!("{name} is going to fail soon", "{name} geht wahrscheinlich bald kaputt")
    } else {
        t!("The hardware of {name} has errors", "Die Hardware von {name} hat Fehler")
    }
}

fn copy_everything() -> (i32, String, String) {
    (COPY, t!("Copy everything", "Alles sichern"), t!("Saves all files that can still be read on the PC.", "Sichert alle Dateien auf dem PC, die noch lesbar sind."))
}

/// What there is to say before the check, or without one.
fn hardware_alone(e: &Entry, hardware: Hardware) -> Dialog {
    let health = hardware.flatten();
    let is_open = matches!(e.state, State::Ready(_));
    let mut d = Dialog { text: about_hardware(health), is_over: true, warning: is_bad(hardware), ..Dialog::default() };
    d.headline = match health {
        Some(h) if h.is_bad() => bad_hardware(e, h),
        Some(_) => t!("The hardware seems to be all right", "Die Hardware scheint in Ordnung zu sein"),
        None => t!("Nothing is known about the hardware", "Über die Hardware ist nichts bekannt"),
    };
    d.text += "\n\n";
    if is_open {
        d.text += &t!(
            "Checking everything is one more strain for the drive. It is best to choose “Copy everything” first.",
            "Eine vollständige Prüfung belastet das Laufwerk zusätzlich. Am besten zuerst „Alles sichern“ wählen.",
        );
        d.choices = vec![copy_everything(), (AGAIN, t!("Check anyway", "Trotzdem prüfen"), t!("Looks for errors in the list of files.", "Sucht Fehler in der Liste der Dateien."))];
    } else {
        d.text += &t!(
            "The list of files was not checked, because HFS Drive cannot open the drive.",
            "Die Liste der Dateien wurde nicht geprüft, weil HFS Drive das Laufwerk nicht öffnen kann.",
        );
    }
    d
}

fn show_hardware(e: &Entry, hardware: Hardware) -> Next {
    match hardware_alone(e, hardware).show_in(&WINDOW) {
        COPY => Next::Copy,
        AGAIN => Next::Again,
        _ => Next::Nothing,
    }
}

// ---- what was found ----

/// One sentence about a problem.
pub fn describe(problem: Problem, count: u64) -> String {
    let (n, size, is_one) = (text::number(count), text::size(count), count == 1);
    match problem {
        Problem::Unreadable if is_one => t!("One place in the lists of the drive cannot be read.", "Eine Stelle in den Listen des Laufwerks ist nicht lesbar."),
        Problem::Unreadable => t!("{n} places in the lists of the drive cannot be read.", "{n} Stellen in den Listen des Laufwerks sind nicht lesbar."),
        Problem::Broken if is_one => t!("One place in the lists of the drive is damaged.", "Eine Stelle in den Listen des Laufwerks ist beschädigt."),
        Problem::Broken => t!("{n} places in the lists of the drive are damaged.", "{n} Stellen in den Listen des Laufwerks sind beschädigt."),
        Problem::Lost if is_one => t!("One file or folder is missing.", "Eine Datei oder ein Ordner fehlt."),
        Problem::Lost => t!("{n} files or folders are missing.", "{n} Dateien oder Ordner fehlen."),
        Problem::Incomplete if is_one => t!("The contents of one file cannot be found completely.", "Der Inhalt einer Datei ist nicht mehr vollständig zu finden."),
        Problem::Incomplete => t!("The contents of {n} files cannot be found completely.", "Der Inhalt von {n} Dateien ist nicht mehr vollständig zu finden."),
        Problem::Overlapping if is_one => t!("One file uses space that also belongs to something else, so its contents may be wrong.", "Eine Datei belegt Platz, der auch zu etwas anderem gehört. Ihr Inhalt ist deshalb vielleicht falsch."),
        Problem::Overlapping => t!("{n} files use the same space as others, so some of them have wrong contents.", "{n} Dateien belegen denselben Platz wie andere. Einige davon haben deshalb falschen Inhalt."),
        Problem::Unprotected => t!("{size} are in use but count as free. New files could overwrite them.", "{size} sind belegt, gelten aber als frei. Neue Dateien könnten sie überschreiben."),
        Problem::Backups if is_one => t!("One place that only older backups need is damaged.", "Eine Stelle, die nur ältere Backups brauchen, ist beschädigt."),
        Problem::Backups => t!("{n} places that only older backups need are damaged.", "{n} Stellen, die nur ältere Backups brauchen, sind beschädigt."),
        Problem::ChangesLost => t!("The newest changes cannot be read.", "Die neuesten Änderungen sind nicht lesbar."),
        Problem::StartLost => t!("The start of the drive cannot be read, and HFS Drive uses the copy of it.", "Der Anfang des Laufwerks ist nicht lesbar. HFS Drive verwendet die Kopie davon."),
        Problem::Marked => t!("The drive is marked as damaged.", "Das Laufwerk ist als beschädigt markiert."),
        Problem::Neighbour => t!("Another volume on the same disk is damaged.", "Ein anderes Volume auf demselben Datenträger ist beschädigt."),
        Problem::Numbers if is_one => t!("One number is wrong, such as the free space or how much is in a folder.", "Eine Angabe stimmt nicht, zum Beispiel der freie Platz oder wie viel in einem Ordner ist."),
        Problem::Numbers => t!("{n} numbers are wrong, such as the free space or how much is in a folder.", "{n} Angaben stimmen nicht, zum Beispiel der freie Platz oder wie viel in einem Ordner ist."),
        Problem::Wasted => t!("{size} count as used although there is nothing.", "{size} gelten als belegt, obwohl dort nichts ist."),
        Problem::Remains if is_one => t!("There are remains of a deleted file.", "Von einer gelöschten Datei sind noch Reste da."),
        Problem::Remains => t!("There are remains of {n} deleted files.", "Von {n} gelöschten Dateien sind noch Reste da."),
        Problem::NoCopy => t!("The copy of the start of the drive cannot be used.", "Die Kopie vom Anfang des Laufwerks ist unbrauchbar."),
        Problem::Journal => t!("The journal of the drive cannot be used. Nothing was waiting in it.", "Das Journal des Laufwerks ist unbrauchbar. Es stand aber nichts mehr darin."),
    }
}

/// What the names of a problem are.
fn about_names(problem: Problem) -> String {
    match problem {
        Problem::Lost => t!("Something is missing in these folders:", "In diesen Ordnern fehlt etwas:"),
        Problem::Wasted => t!("These files are empty. Maybe they were not before:", "Diese Dateien sind leer. Vielleicht waren sie es vorher nicht:"),
        _ => t!("Affected:", "Betroffen:"),
    }
}

/// How many files and folders there are.
pub fn amount(r: &Report) -> String {
    let (files, folders) = (text::number(r.files), text::number(r.folders));
    match (r.files, r.folders) {
        (1, 0) => t!("1 file", "1 Datei"),
        (_, 0) => t!("{files} files", "{files} Dateien"),
        (1, 1) => t!("1 file and 1 folder", "1 Datei und 1 Ordner"),
        (1, _) => t!("1 file and {folders} folders", "1 Datei und {folders} Ordner"),
        (_, 1) => t!("{files} files and 1 folder", "{files} Dateien und 1 Ordner"),
        _ => t!("{files} files and {folders} folders", "{files} Dateien und {folders} Ordner"),
    }
}

/// The format from before 1998.
fn is_old(e: &Entry) -> bool {
    matches!(e.state, State::Ready(Some(ReadOnly::OldFormat | ReadOnly::OldDamaged)))
}

/// What the user can do about it.
fn advice(e: &Entry, r: &Report) -> String {
    let first_aid = || t!("First Aid in Disk Utility on a Mac", "„Erste Hilfe“ im Festplattendienstprogramm am Mac");
    let is_old = is_old(e);
    if !r.has_damage() {
        if r.problems.values().any(|f| !f.names.is_empty()) {
            // Repairing would free the space, and nobody could find the contents any more.
            return t!(
                "All files are there, but some of them are empty and may have lost their contents. Look at these before you repair the drive on a Mac.",
                "Alle Dateien sind da, aber einige davon sind leer und haben vielleicht ihren Inhalt verloren. Diese am besten ansehen, bevor das Laufwerk an einem Mac repariert wird.",
            );
        }
        let files = t!("All files are there. ", "Alle Dateien sind da. ");
        // Newer Macs do not know the old format any more, and nobody has to repair an image.
        return if is_old || e.image { files } else { let aid = first_aid(); files + &t!("{aid} can correct this.", "{aid} kann das korrigieren.") };
    }
    if r.problems.contains_key(&Problem::Unreadable) && !e.image {
        return t!(
            "The drive may be failing. Choose “Copy everything” as soon as possible, and do not store anything new on it.",
            "Vielleicht geht das Laufwerk gerade kaputt. Am besten gleich „Alles sichern“ wählen und nichts Neues mehr darauf speichern.",
        );
    }
    let copy = t!("Everything that is left can still be copied, so it is best to choose “Copy everything” first. ", "Alles, was noch da ist, lässt sich kopieren. Am besten zuerst „Alles sichern“ wählen. ");
    copy + &if e.image {
        t!("If it was downloaded or copied, it may help to do that again.", "Wurde es heruntergeladen oder kopiert, hilft es vielleicht, das zu wiederholen.")
    } else if is_old {
        String::new()
    } else {
        let aid = first_aid();
        let mut then = t!("After that, {aid} can try to repair the drive.", "Danach kann {aid} versuchen, das Laufwerk zu reparieren.");
        if e.write {
            then += &t!(" Until then, HFS Drive does not write anything new to it.", " Bis dahin schreibt HFS Drive nichts Neues mehr darauf.");
        }
        then
    }
}

fn result(e: &Entry, r: &Report, hardware: Hardware) -> Dialog {
    let mut d = about_files(e, r);
    let Some(health) = hardware else { return d };
    let about = about_hardware(health);
    match health {
        Some(h) if h.is_bad() => {
            // Nothing else is as urgent.
            d.warning = true;
            d.text = format!("{about}\n\n{}", d.text);
            if !r.has_damage() {
                d.headline = bad_hardware(e, h);
                d.choices.insert(0, copy_everything());
            }
        }
        _ => d.text += &format!("\n\n{about}"),
    }
    d
}

/// The result without what the hardware says.
fn about_files(e: &Entry, r: &Report) -> Dialog {
    let (name, amount) = (text::name(e), amount(r));
    let mut d = Dialog { is_over: true, ..Dialog::default() };
    if r.is_fine() {
        d.headline = t!("No errors were found", "Keine Fehler gefunden");
        // In the old format, nobody looks at the used space, because this program does not know everything that needs some.
        d.text = if is_old(e) {
            t!("{name} has {amount}. Their list is in order.", "{name} hat {amount}. Ihre Liste ist in Ordnung.")
        } else {
            t!("{name} has {amount}. Their list is in order, and the used space matches it.", "{name} hat {amount}. Ihre Liste ist in Ordnung, und der belegte Platz passt dazu.")
        } + "\n\n" + &t!("What is inside of the files was not checked.", "Was in den Dateien steht, wurde nicht geprüft.");
        return d;
    }
    d.warning = r.has_damage();
    let is_only_next_to_it = r.problems.keys().all(|p| *p == Problem::Neighbour || p.is_harmless());
    d.headline = if !r.has_damage() {
        t!("Only small errors on {name}", "Nur kleine Fehler auf {name}")
    } else if is_only_next_to_it {
        t!("The disk with {name} is damaged", "Der Datenträger mit {name} ist beschädigt")
    } else {
        t!("{name} is damaged", "{name} ist beschädigt")
    };
    let lines: Vec<String> = r.problems.iter().map(|(p, f)| describe(*p, f.count)).collect();
    d.text = format!("{}\n\n{}", lines.join("\n"), advice(e, r).trim_end());
    if r.has_damage() {
        d.choices.push(copy_everything());
    }
    if r.problems.values().any(|f| !f.names.is_empty()) {
        d.choices.push((DETAILS, t!("Show the affected files", "Betroffene Dateien anzeigen"), t!("Opens a text file with their names.", "Öffnet eine Textdatei mit den Namen.")));
    }
    d
}

const COPY: i32 = CHOICE;
const DETAILS: i32 = CHOICE + 1;
const AGAIN: i32 = CHOICE + 2;

fn show_end(e: &Entry, end: &CheckEnd, hardware: Hardware) -> Next {
    let name = text::name(e);
    let again = || vec![(AGAIN, t!("Try again", "Noch einmal versuchen"), String::new())];
    let (d, report) = match end {
        CheckEnd::Done(r) => (result(e, r, hardware), Some(r)),
        CheckEnd::Stopped => return Next::Nothing,
        CheckEnd::Closed | CheckEnd::Unknown => (
            Dialog {
                headline: t!("The check was not finished", "Die Prüfung wurde nicht fertig"),
                text: t!(
                    "Something else has happened to {name} meanwhile. For example, it was ejected, or writing was allowed or switched off.",
                    "Mit {name} ist inzwischen etwas anderes passiert. Zum Beispiel wurde es ausgeworfen, oder Schreiben wurde erlaubt oder ausgeschaltet.",
                ),
                ..Dialog::default()
            },
            None,
        ),
        CheckEnd::Disturbed => (
            Dialog {
                headline: t!("The check was not finished", "Die Prüfung wurde nicht fertig"),
                text: t!(
                    "Too much on {name} has changed meanwhile. Try again when nothing is being copied to it.",
                    "Auf {name} hat sich inzwischen zu viel geändert. Bitte noch einmal versuchen, wenn nichts mehr darauf kopiert wird.",
                ),
                choices: again(),
                ..Dialog::default()
            },
            None,
        ),
        CheckEnd::Failed(_) => (
            Dialog {
                headline: t!("{name} could not be checked", "{name} ließ sich nicht prüfen"),
                text: t!(
                    "HFS Drive did not get a usable answer from the drive. It may be busy, it may have been unplugged, or it is failing.",
                    "HFS Drive hat vom Laufwerk keine brauchbare Antwort bekommen. Vielleicht ist es gerade beschäftigt, wurde abgezogen oder ist defekt.",
                ),
                choices: again(),
                warning: true,
                ..Dialog::default()
            },
            None,
        ),
    };
    let d = Dialog { is_over: true, ..d };
    loop {
        match d.show_in(&WINDOW) {
            COPY => return Next::Copy,
            AGAIN => return Next::Again,
            DETAILS => {
                match report.map(|r| write_details(e, r)) {
                    Some(Ok(file)) => dialog::open(&file.to_string_lossy()),
                    Some(Err(e)) => log!("the list of affected files could not be written: {e}"),
                    None => {}
                }
                // After a look at it, the user can still go on.
            }
            _ => return Next::Nothing,
        }
    }
}

/// Everything about the result, with all names.
fn details(e: &Entry, r: &Report) -> String {
    let (name, time) = (text::name(e), log::now());
    let mut out = t!("Check of {name}, {time}", "Prüfung von {name}, {time}") + "\n\n" + &amount(r) + "\n";
    for (problem, found) in &r.problems {
        out += &format!("\n{}\n", describe(*problem, found.count));
        if !found.names.is_empty() {
            out += &format!("{}\n", about_names(*problem));
            found.names.iter().for_each(|n| out += &format!("    {n}\n"));
            if found.names.len() >= hfsplus::check::MOST_NAMES {
                out += &t!("    and maybe more\n", "    und vielleicht weitere\n");
            }
        }
    }
    out.replace('\n', "\r\n")
}

/// Writes the names into a file that the user can read or keep.
fn write_details(e: &Entry, r: &Report) -> io::Result<PathBuf> {
    let name = format!("{} {}.txt", t!("HFS Drive check", "HFS Drive Prüfung"), log::now().replace(':', "."));
    let file = std::env::temp_dir().join(name);
    // With this mark, every program knows how the text is written.
    std::fs::write(&file, format!("\u{FEFF}{}", details(e, r)))?;
    Ok(file)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::FINDINGS;
    use hfsplus::check::Found;

    fn entry(state: State) -> Entry {
        Entry {
            key: "1.1".into(), letter: Some('E'), label: "Fotos".into(), size: 1 << 30, image: false, external: true, locked: false,
            write: false, apfs: false, state, hint: String::new(),
        }
    }

    fn report(problems: &[(Problem, u64, &[&str])]) -> Report {
        let problems = problems.iter().map(|(p, count, names)| (*p, Found { count: *count, names: names.iter().map(|n| n.to_string()).collect(), notes: Vec::new() }));
        Report { files: 1234, folders: 56, problems: problems.collect() }
    }

    const READ: State = State::Ready(Some(ReadOnly::Requested));

    #[test]
    fn every_problem_has_words() {
        let mut all: Vec<String> = FINDINGS.iter().flat_map(|p| [1, 2, 12_345].map(|n| describe(*p, n))).collect();
        assert!(all.iter().all(|t| t.ends_with('.') && !t.contains("{") && t.len() > 15));
        all.sort();
        all.dedup();
        assert!(all.len() > 2 * FINDINGS.len(), "{all:#?}");
    }

    #[test]
    fn small_errors_are_no_reason_to_worry() {
        let e = entry(READ);
        let d = about_files(&e, &report(&[]));
        assert!(!d.warning && d.choices.is_empty() && d.text.contains("Fotos (E:)"));
        assert_ne!(about_files(&entry(State::Ready(Some(ReadOnly::OldFormat))), &report(&[])).text, d.text);
        let d = about_files(&e, &report(&[(Problem::Numbers, 3, &[]), (Problem::Wasted, 8192, &[])]));
        assert!(!d.warning && d.choices.is_empty());
        // Nobody knows whether these files were empty before.
        let empty = about_files(&e, &report(&[(Problem::Wasted, 8192, &["\\leer.txt"])]));
        assert!(!empty.warning && empty.choices.iter().map(|c| c.0).eq([DETAILS]) && empty.text != d.text);
        let d = about_files(&e, &report(&[(Problem::Broken, 1, &[]), (Problem::Numbers, 3, &[])]));
        assert!(d.warning && d.choices.len() == 1 && d.choices[0].0 == COPY);
        let d = about_files(&e, &report(&[(Problem::Lost, 2, &["\\a", "\\b"])]));
        assert_eq!(d.choices.iter().map(|c| c.0).collect::<Vec<_>>(), [COPY, DETAILS]);
        // Nothing is wrong with the volume itself.
        let next = about_files(&e, &report(&[(Problem::Neighbour, 1, &[]), (Problem::Numbers, 1, &[])]));
        assert!(next.warning && next.headline != d.headline);
    }

    const GOOD: Health =
        Health { is_failing: false, unreadable: 0, replaced: 0, errors: 0, is_too_hot: false, used: Some(3), temperature: Some(41), hours: Some(29_876) };

    #[test]
    fn everything_about_the_hardware_has_words() {
        let all = [
            None, Some(Health::default()), Some(GOOD), Some(Health { is_failing: true, ..GOOD }), Some(Health { unreadable: 1, ..GOOD }),
            Some(Health { unreadable: 5, ..GOOD }), Some(Health { replaced: 1, ..GOOD }), Some(Health { replaced: 5, ..GOOD }), Some(Health { errors: 1, ..GOOD }),
            Some(Health { errors: 5, ..GOOD }), Some(Health { used: Some(100), ..GOOD }), Some(Health { is_too_hot: true, ..GOOD }),
            Some(Health { is_failing: true, unreadable: 5, replaced: 5, errors: 5, is_too_hot: true, used: Some(120), ..GOOD }),
        ]
        .map(about_hardware);
        assert_eq!(all.iter().collect::<std::collections::BTreeSet<_>>().len(), all.len());
        assert!(all.iter().all(|t| t.lines().next().unwrap().ends_with('.') && !t.contains('{') && !t.contains("  ")), "{all:#?}");
        assert!(all[1].lines().count() == 1 && all[2].contains("41 °C, 29") && all[2].contains("3 %"));
    }

    #[test]
    fn a_failing_drive_comes_first() {
        let (e, fine, small, damaged) = (entry(READ), report(&[]), report(&[(Problem::Numbers, 1, &[])]), report(&[(Problem::Lost, 1, &["\\a"])]));
        let bad = Some(Some(Health { unreadable: 5, ..GOOD }));
        let is_first = |d: &Dialog| d.text.starts_with(about_hardware(bad.unwrap()).as_str());
        let numbers = |d: &Dialog| d.choices.iter().map(|c| c.0).collect::<Vec<_>>();
        for r in [&fine, &small] {
            let d = result(&e, r, bad);
            assert!(d.warning && is_first(&d) && numbers(&d) == [COPY] && d.headline.contains("Fotos (E:)"));
        }
        let d = result(&e, &damaged, bad);
        assert!(d.warning && is_first(&d) && numbers(&d) == [COPY, DETAILS] && d.headline == about_files(&e, &damaged).headline);
        // Everything else is only worth a sentence at the end.
        for other in [None, Some(GOOD), Some(Health { replaced: 5, ..GOOD })] {
            let d = result(&e, &fine, Some(other));
            assert!(!d.warning && d.choices.is_empty() && d.text.ends_with(about_hardware(other).as_str()));
        }
        assert_eq!(result(&e, &fine, None).text, about_files(&e, &fine).text);

        // Before the check, the user can still decide against it.
        let d = hardware_alone(&e, bad);
        assert!(d.warning && is_first(&d) && numbers(&d) == [COPY, AGAIN]);
        // A volume that cannot be opened cannot be copied either.
        let closed = entry(State::Failed(crate::protocol::Problem::Unreadable));
        let all = [bad, Some(Some(GOOD)), Some(None)].map(|h| hardware_alone(&closed, h));
        assert!(all.iter().all(|d| d.choices.is_empty()) && all[0].warning && !all[1].warning && !all[2].warning);
        assert!(all[0].headline != all[1].headline && all[1].headline != all[2].headline);
    }

    #[test]
    fn the_advice_fits_to_the_drive() {
        let damage = report(&[(Problem::Broken, 1, &[])]);
        let failing = report(&[(Problem::Unreadable, 1, &[])]);
        let small = report(&[(Problem::Numbers, 1, &[])]);
        let (stick, old) = (entry(READ), entry(State::Ready(Some(ReadOnly::OldFormat))));
        let (image, written) = (Entry { image: true, ..stick.clone() }, Entry { write: true, ..stick.clone() });
        let all = [
            advice(&stick, &damage), advice(&stick, &failing), advice(&stick, &small), advice(&old, &damage), advice(&image, &damage),
            advice(&image, &small), advice(&written, &damage),
        ];
        // Only the image and the old drive say the same about small errors.
        assert_eq!(advice(&old, &small), advice(&image, &small));
        assert_eq!(all.iter().collect::<std::collections::BTreeSet<_>>().len(), all.len());
        assert!(advice(&image, &failing) == advice(&image, &damage));
        let is_about_macs = |t: &str| t.contains("Mac");
        assert!(is_about_macs(&all[0]) && !is_about_macs(&all[3]) && !is_about_macs(&all[4]) && !is_about_macs(&all[1]));
    }

    #[test]
    fn all_names_are_in_the_file() {
        let (e, r) = (entry(READ), report(&[(Problem::Lost, 9, &["\\Bilder"]), (Problem::Incomplete, 1, &["\\Größe\\日本.txt"])]));
        let file = write_details(&e, &r).unwrap();
        let text = std::fs::read_to_string(&file).unwrap();
        std::fs::remove_file(&file).unwrap();
        assert!(["\u{FEFF}", "Fotos (E:)", "    \\Bilder\r\n", "    \\Größe\\日本.txt\r\n"].iter().all(|t| text.contains(t)), "{text}");
        assert!(!text.replace("\r\n", "").contains('\n'));
    }
}
