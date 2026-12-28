//! The windows around looking for errors on a volume: how far it is, and what was found. They run in a thread of their own,
//! so that the symbol next to the clock can still be used. The work is done where the volume is open.

use crate::dialog::{self, CHOICE, Dialog, Work};
use crate::manager::Manager;
use crate::protocol::{CheckEnd, Entry, PIPE, State};
use crate::{log, pipe, save, t, text};
use hfsplus::check::{Problem, Report};
use hfsplus::volume::ReadOnly;
use std::io;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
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

/// Looks for errors on an open volume, or puts the window about it in front.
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
            let mut next = Next::Again;
            while next == Next::Again {
                next = match work(&e, images.clone()) {
                    Some(Ok(end)) => show_end(&e, &end),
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

/// How far a check is, for the window.
#[derive(Default)]
struct Status {
    done: AtomicU64,
    all: AtomicU64,
    is_unwanted: AtomicBool,
    is_finished: AtomicBool,
}

impl Work for Status {
    fn is_finished(&self) -> bool {
        self.is_finished.load(Ordering::Relaxed)
    }
    fn stop(&self) {
        self.is_unwanted.store(true, Ordering::Relaxed);
    }
    fn is_stopped(&self) -> bool {
        self.is_unwanted.load(Ordering::Relaxed)
    }
    fn part(&self) -> Option<f64> {
        let (done, all) = (self.done.load(Ordering::Relaxed), self.all.load(Ordering::Relaxed));
        (all > 0).then(|| done as f64 / all as f64)
    }
    fn text(&self) -> String {
        if self.is_stopped() {
            return t!("Stopping …", "Wird angehalten …");
        }
        t!("The list of all files and the used space are being compared.", "Die Liste aller Dateien und der belegte Platz werden verglichen.")
    }
}

/// Runs the check and shows how far it is if that takes longer. Nothing if the user has stopped it, and an error if the service
/// does not answer.
fn work(e: &Entry, images: Arc<Manager>) -> Option<io::Result<CheckEnd>> {
    let status = Arc::new(Status::default());
    let (finished, wait) = mpsc::channel();
    let (key, is_image, s) = (e.key.clone(), e.image, status.clone());
    std::thread::spawn(move || {
        let tell = |done, all| {
            s.done.store(done, Ordering::Relaxed);
            s.all.store(all, Ordering::Relaxed);
            !s.is_stopped()
        };
        let end = if is_image { Ok(images.check(&key, tell)) } else { pipe::check(PIPE, &key, tell) };
        if let Err(e) = &end {
            log!("the service did not finish a check: {e}");
        }
        s.is_finished.store(true, Ordering::Relaxed);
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
    Some(end).filter(|end| !matches!(end, Ok(CheckEnd::Stopped)))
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

fn result(e: &Entry, r: &Report) -> Dialog {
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
        d.choices.push((COPY, t!("Copy everything", "Alles sichern"), t!("Saves all files that can still be read on the PC.", "Sichert alle Dateien auf dem PC, die noch lesbar sind.")));
    }
    if r.problems.values().any(|f| !f.names.is_empty()) {
        d.choices.push((DETAILS, t!("Show the affected files", "Betroffene Dateien anzeigen"), t!("Opens a text file with their names.", "Öffnet eine Textdatei mit den Namen.")));
    }
    d
}

const COPY: i32 = CHOICE;
const DETAILS: i32 = CHOICE + 1;
const AGAIN: i32 = CHOICE + 2;

fn show_end(e: &Entry, end: &CheckEnd) -> Next {
    let name = text::name(e);
    let again = || vec![(AGAIN, t!("Try again", "Noch einmal versuchen"), String::new())];
    let (d, report) = match end {
        CheckEnd::Done(r) => (result(e, r), Some(r)),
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
        let d = result(&e, &report(&[]));
        assert!(!d.warning && d.choices.is_empty() && d.text.contains("Fotos (E:)"));
        assert_ne!(result(&entry(State::Ready(Some(ReadOnly::OldFormat))), &report(&[])).text, d.text);
        let d = result(&e, &report(&[(Problem::Numbers, 3, &[]), (Problem::Wasted, 8192, &[])]));
        assert!(!d.warning && d.choices.is_empty());
        // Nobody knows whether these files were empty before.
        let empty = result(&e, &report(&[(Problem::Wasted, 8192, &["\\leer.txt"])]));
        assert!(!empty.warning && empty.choices.iter().map(|c| c.0).eq([DETAILS]) && empty.text != d.text);
        let d = result(&e, &report(&[(Problem::Broken, 1, &[]), (Problem::Numbers, 3, &[])]));
        assert!(d.warning && d.choices.len() == 1 && d.choices[0].0 == COPY);
        let d = result(&e, &report(&[(Problem::Lost, 2, &["\\a", "\\b"])]));
        assert_eq!(d.choices.iter().map(|c| c.0).collect::<Vec<_>>(), [COPY, DETAILS]);
        // Nothing is wrong with the volume itself.
        let next = result(&e, &report(&[(Problem::Neighbour, 1, &[]), (Problem::Numbers, 1, &[])]));
        assert!(next.warning && next.headline != d.headline);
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
