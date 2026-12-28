//! The windows around copying a whole drive: what and where to, how far it is, and how it ended. They run in
//! a thread of their own, so that the symbol next to the clock can still be used. The work is in [`copy`].

use crate::copy::{self, End, Job, Outcome, Progress, Status, describe, files, folder_name};
use crate::dialog::{self, BESIDE, CHOICE, Dialog};
use crate::protocol::{Entry, State};
use crate::win::wide;
use crate::{choose, t, text};
use hfsplus::volume::ReadOnly;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::UI::Controls::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

/// One drive after the other is enough.
static RUNNING: AtomicBool = AtomicBool::new(false);
/// The label of the drive that is being copied, and how far it is.
static CURRENT: Mutex<Option<(String, Arc<Progress>)>> = Mutex::new(None);
/// The text changes at most this often, so that it can be read.
const CALM: Duration = Duration::from_millis(400);
/// The speed is measured over this time, and nobody hears about it before some of it has passed.
const MEASURED: Duration = Duration::from_secs(60);
const AT_FIRST: Duration = Duration::from_secs(8);
/// A drive that is away longer than this does not come back by itself.
const PATIENCE: Duration = Duration::from_secs(60);
/// Letters of a path that fit into one line.
const LINE: usize = 58;
const STOP: i32 = CHOICE;

/// Copies everything from a drive with a letter, or puts the window about it in front.
pub fn start(e: &Entry) {
    if RUNNING.swap(true, Ordering::Relaxed) {
        let h = BESIDE.load(Ordering::Relaxed) as HWND;
        if !h.is_null() {
            unsafe {
                ShowWindow(h, SW_RESTORE);
                SetForegroundWindow(h);
            }
        }
        return;
    }
    struct Done;
    impl Drop for Done {
        fn drop(&mut self) {
            RUNNING.store(false, Ordering::Relaxed);
        }
    }
    let e = e.clone();
    std::thread::spawn(move || {
        let _done = Done;
        all_steps(&e);
    });
}

/// A Mac is writing to a backup. That can happen while it is being copied.
pub fn on_change(label: &str) {
    if let Some((current, progress)) = &*CURRENT.lock().unwrap_or_else(|e| e.into_inner())
        && current == label
    {
        progress.doubt(t!(
            "A Mac has written to this backup at the same time. Some copies may be wrong. Wait until the Mac is done, eject the backup, open it again and copy it once more.",
            "Ein Mac hat gleichzeitig in dieses Backup geschrieben. Manche Kopien sind vielleicht falsch. Bitte warten, bis der Mac fertig ist, das Backup auswerfen, neu öffnen und noch einmal sichern.",
        ));
    }
}

fn about_gaps(e: &Entry) -> String {
    match e.state {
        State::Ready(Some(ReadOnly::ChangesLost)) => t!(
            "The newest changes on this drive cannot be read. So files that were changed last may be missing or old.",
            "Die neuesten Änderungen auf diesem Laufwerk sind nicht lesbar. Zuletzt geänderte Dateien fehlen deshalb vielleicht oder sind älter.",
        ),
        _ => t!(
            "The list of files on this drive is damaged, so some of them may be missing.",
            "Die Liste der Dateien auf diesem Laufwerk ist beschädigt. Deshalb fehlen vielleicht einige.",
        ),
    }
}

/// Volumes with a damaged list of files. Their keys are never used again for others.
static DAMAGED: Mutex<Vec<String>> = Mutex::new(Vec::new());

/// The list of files on a drive turned out to be damaged. That can happen at any time, also between the click of the
/// user and the first file.
pub fn on_damage(e: &Entry) {
    DAMAGED.lock().unwrap_or_else(|e| e.into_inner()).push(e.key.clone());
    if let Some((current, progress)) = &*CURRENT.lock().unwrap_or_else(|e| e.into_inner())
        && *current == e.label
    {
        progress.doubt(about_gaps(e));
    }
}

fn has_gaps(e: &Entry) -> bool {
    e.state.has_gaps() || DAMAGED.lock().unwrap_or_else(|e| e.into_inner()).contains(&e.key)
}

/// What the user wants after seeing how it ended.
#[derive(PartialEq)]
enum Next {
    Nothing,
    /// The same once more, which goes on where it was.
    Again,
    OtherFolder,
}

fn all_steps(e: &Entry) -> Option<()> {
    let root = PathBuf::from(format!("{}:\\", e.letter?));
    let label = folder_name(&e.label);
    let is_time_machine = matches!(e.state, State::Ready(Some(ReadOnly::ApfsSpecial | ReadOnly::ListDamaged | ReadOnly::ChangesLost)));
    let mut job = Job {
        from: root.clone(),
        identity: 0,
        name: label,
        to: PathBuf::new(),
        without: None,
        remark: None,
        dangerous: Vec::new(),
        patience: PATIENCE,
        segment: copy::SEGMENT,
    };
    let all = backups(&root, is_time_machine);
    if !all.is_empty() {
        match choose_backup(&root, &all)? {
            Some(from) => {
                let date = from.file_name().unwrap_or_default().to_string_lossy();
                job.name = format!("{} {date}", job.name).trim_end().into();
                job.from = from;
            }
            None => {
                job.without = Some(BACKUPS.into());
                job.remark = Some(t!("The backups of Time Machine were left out.", "Die Backups von Time Machine wurden weggelassen."));
            }
        }
    }
    job.identity = copy::identity(&job.from);
    let mut next = Next::OtherFolder;
    while next != Next::Nothing {
        if next == Next::OtherFolder {
            let name = &job.name;
            job.to = choose::target(&t!("Choose a folder for the copy of {name}", "Ordner für die Sicherung von {name} auswählen"))?;
        }
        let (outcome, status) = if job.to.starts_with(&root) {
            (Outcome::new(End::Inside, job.to.clone()), Status::default())
        } else {
            work(&job, e)
        };
        // If this happens again and again with the same file, it has to be left out.
        if matches!(outcome.end, End::SourceGone) && !status.current.is_empty() {
            job.dangerous.push(status.current.clone());
        }
        next = show_end(&job, &outcome, &status);
    }
    Some(())
}

// ---- Time Machine ----

/// The folder for all backups on HFS+.
const BACKUPS: &str = "Backups.backupdb";

/// The backups of Time Machine on a drive, the newest one last. Each of them shows all files of that time.
pub fn backups(root: &Path, is_time_machine: bool) -> Vec<PathBuf> {
    let folders = |p: &Path| -> Vec<PathBuf> {
        let all = std::fs::read_dir(p).into_iter().flatten().flatten();
        all.filter(|e| e.file_type().is_ok_and(|t| t.is_dir())).map(|e| e.path()).collect()
    };
    let is_backup = |p: &PathBuf| p.file_name().and_then(|n| n.to_str()).is_some_and(is_date);
    // On HFS+, they are in a folder for every Mac. On APFS, they are the drive.
    let mut list: Vec<PathBuf> = folders(&root.join(BACKUPS)).iter().flat_map(|mac| folders(mac)).filter(is_backup).collect();
    if is_time_machine {
        list.extend(folders(root).into_iter().filter(is_backup));
    }
    list.sort_by_key(|p| p.file_name().map(|n| n.to_owned()));
    list
}

/// For example "2024-05-31-120000".
fn is_date(name: &str) -> bool {
    let shape: String = name.chars().map(|c| if c.is_ascii_digit() { '0' } else { c }).collect();
    shape == "0000-00-00-000000"
}

/// Whether there is something else on a drive with backups.
fn has_more(root: &Path) -> bool {
    // Time Machine makes the second one itself, so that a Mac can start from the drive.
    let is_other = |name: &str| !name.starts_with('.') && ![BACKUPS, "tmbootpicker.efi"].contains(&name);
    let mut all = std::fs::read_dir(root).into_iter().flatten().flatten();
    root.join(BACKUPS).is_dir() && all.any(|e| is_other(&e.file_name().to_string_lossy()))
}

/// The folder that is copied, or `None` for everything except the backups. Nothing at all if the user
/// does not want it.
fn choose_backup(root: &Path, all: &[PathBuf]) -> Option<Option<PathBuf>> {
    let newest = all.last()?;
    let (n, mut date) = (all.len(), newest.file_name()?.to_string_lossy().into_owned());
    // Several Macs can use the same drive.
    if let Some(mac) = newest.parent().filter(|p| *p != root).and_then(|p| p.file_name()) {
        date = format!("{}, {date}", mac.to_string_lossy());
    }
    let mut d = Dialog {
        headline: t!("Which backup should be copied?", "Welches Backup soll gesichert werden?"),
        text: t!(
            "This drive has {n} backups of Time Machine. Each of them shows all files of that time, so a copy of all backups would need very much space.",
            "Auf diesem Laufwerk sind {n} Backups von Time Machine. Jedes davon zeigt alle Dateien von damals. Eine Kopie von allen Backups würde deshalb sehr viel Platz brauchen.",
        ),
        choices: vec![
            (CHOICE, t!("The newest backup", "Das neueste Backup"), date),
            (
                CHOICE + 1,
                t!("Another backup, or only a folder", "Ein anderes Backup oder nur ein Ordner"),
                t!("You choose it in the next window.", "Auswahl im nächsten Fenster."),
            ),
        ],
        ..Dialog::default()
    };
    if has_more(root) {
        d.choices.push((
            CHOICE + 2,
            t!("Everything except the backups", "Alles außer den Backups"),
            t!("There are also other files on this drive.", "Auf dem Laufwerk liegen auch noch andere Dateien."),
        ));
    }
    match d.show() {
        CHOICE => Some(Some(newest.clone())),
        n if n == CHOICE + 2 => Some(None),
        n if n == CHOICE + 1 => {
            let folder = choose::folder_on(root, &t!("Choose a backup or a folder", "Backup oder Ordner auswählen"))?;
            if folder.starts_with(root) {
                return Some(Some(folder));
            }
            let headline = t!("This folder is not on the Mac drive", "Dieser Ordner liegt nicht auf dem Mac-Laufwerk");
            Dialog { headline, warning: true, ..Dialog::default() }.show();
            None
        }
        _ => None,
    }
}

// ---- how far it is ----

/// Everything the window needs while it is open.
struct Window<'a> {
    progress: &'a Progress,
    is_finished: &'a dyn Fn() -> bool,
    /// The work has ended, so the window may close.
    closing: Cell<bool>,
    /// The bar shows how much is done, and not only that something happens.
    counted: Cell<bool>,
    changed: Cell<Option<Instant>>,
    text: RefCell<String>,
    speed: RefCell<Speed>,
}

/// Copies and shows how far it is, until it is done or the user stops it.
fn work(job: &Job, e: &Entry) -> (Outcome, Status) {
    struct Over;
    impl Drop for Over {
        fn drop(&mut self) {
            CURRENT.lock().unwrap_or_else(|e| e.into_inner()).take();
        }
    }
    let progress = Arc::new(Progress::default());
    *CURRENT.lock().unwrap_or_else(|e| e.into_inner()) = Some((e.label.clone(), progress.clone()));
    if has_gaps(e) {
        progress.doubt(about_gaps(e));
    }
    let _over = Over;
    let outcome = std::thread::scope(|s| {
        let work = s.spawn(|| copy::run(job, &progress));
        show_progress(&job.name, &progress, &|| work.is_finished());
        work.join().unwrap_or_else(|e| std::panic::resume_unwind(e))
    });
    let status = progress.now();
    (outcome, status)
}

fn show_progress(name: &str, progress: &Progress, is_finished: &dyn Fn() -> bool) {
    let window = Window {
        progress,
        is_finished,
        closing: Cell::new(false),
        counted: Cell::new(false),
        changed: Cell::new(None),
        text: RefCell::default(),
        speed: RefCell::default(),
    };
    let [title, headline, content, footer, stop] = [
        text::NAME.into(),
        t!("{name} is being copied", "{name} wird gesichert"),
        progress_text(&Status { counting: true, ..Status::default() }, None),
        t!(
            "Every copy is read again and compared. You can stop at any time and go on later.",
            "Jede Kopie wird noch einmal gelesen und verglichen. Anhalten geht jederzeit, später geht es dort weiter."
        ),
        t!("Stop", "Anhalten"),
    ]
    .map(wide);
    let button = TASKDIALOG_BUTTON { nButtonID: STOP, pszButtonText: stop.as_ptr() };
    let mut config: TASKDIALOGCONFIG = unsafe { std::mem::zeroed() };
    config.cbSize = size_of::<TASKDIALOGCONFIG>() as u32;
    config.dwFlags = TDF_ALLOW_DIALOG_CANCELLATION
        | TDF_CAN_BE_MINIMIZED
        | TDF_CALLBACK_TIMER
        | TDF_SHOW_MARQUEE_PROGRESS_BAR
        | TDF_USE_HICON_MAIN;
    config.pszWindowTitle = title.as_ptr();
    config.Anonymous1 = TASKDIALOGCONFIG_0 { hMainIcon: dialog::program_icon(true) };
    config.pszMainInstruction = headline.as_ptr();
    config.pszContent = content.as_ptr();
    config.pszFooter = footer.as_ptr();
    config.cButtons = 1;
    config.pButtons = &button;
    config.pfCallback = Some(on_event);
    config.lpCallbackData = &raw const window as isize;
    config.cxWidth = 270;
    let r = unsafe { TaskDialogIndirect(&config, null_mut(), null_mut(), null_mut()) };
    BESIDE.store(0, Ordering::Relaxed);
    if r < 0 {
        // The work goes on without a window.
        crate::log!("the window for the progress could not be shown: {r:#x}");
    }
}

unsafe extern "system" fn on_event(h: HWND, event: i32, _: WPARAM, _: LPARAM, window: isize) -> i32 {
    let window = unsafe { &*(window as *const Window) };
    let send = |message: i32, w: usize, l: isize| unsafe { SendMessageW(h, message as u32, w, l) };
    match event {
        TDN_CREATED => {
            BESIDE.store(h as usize, Ordering::Relaxed);
            send(TDM_SET_PROGRESS_BAR_MARQUEE, 1, 0);
            for (size, large) in [(ICON_SMALL, false), (ICON_BIG, true)] {
                send(WM_SETICON as i32, size as usize, dialog::program_icon(large) as isize);
            }
            unsafe { SetForegroundWindow(h) };
        }
        TDN_BUTTON_CLICKED if window.closing.get() => {}
        // Also the cross in the corner. The file it is working on has to come to an end first.
        TDN_BUTTON_CLICKED => {
            window.progress.stop();
            send(TDM_ENABLE_BUTTON, STOP as usize, 0);
            return S_FALSE;
        }
        TDN_TIMER if (window.is_finished)() => {
            window.closing.set(true);
            unsafe { PostMessageW(h, TDM_CLICK_BUTTON as u32, IDCANCEL as usize, 0) };
        }
        TDN_TIMER if window.changed.get().is_none_or(|t| t.elapsed() >= CALM) => {
            window.changed.set(Some(Instant::now()));
            let status = window.progress.now();
            let text = if window.progress.is_stopped() {
                t!("Stopping …\n\n", "Wird angehalten …\n\n")
            } else {
                progress_text(&status, window.speed.borrow_mut().time_left(&status, Instant::now()))
            };
            if *window.text.borrow() != text {
                send(TDM_SET_ELEMENT_TEXT, TDE_CONTENT as usize, wide(&text).as_ptr() as isize);
                window.text.replace(text);
            }
            if status.counting || status.all == 0 {
                return S_OK;
            }
            if !window.counted.replace(true) {
                send(TDM_SET_PROGRESS_BAR_MARQUEE, 0, 0);
                send(TDM_SET_MARQUEE_PROGRESS_BAR, 0, 0);
                send(TDM_SET_PROGRESS_BAR_RANGE, 0, 1000 << 16);
            }
            let part = (status.done.min(status.all) as f64 / status.all as f64 * 1000.0) as usize;
            send(TDM_SET_PROGRESS_BAR_POS, part, 0);
            // This is what the taskbar shows.
            unsafe { SetWindowTextW(h, wide(format!("{} % {}", part / 10, text::NAME)).as_ptr()) };
        }
        _ => {}
    }
    S_OK
}

/// Always has three lines, so that the window does not change its size.
fn progress_text(s: &Status, left: Option<Duration>) -> String {
    let waiting = || t!("The drive does not answer. Waiting for it …", "Das Laufwerk antwortet nicht. Es wird gewartet …");
    if s.counting {
        let (n, second) = (text::number(s.all_files), if s.waiting { waiting() } else { String::new() });
        return t!("The files are being counted: {n}\n{second}\n", "Die Dateien werden gezählt: {n}\n{second}\n");
    }
    let (done, all) = (text::number(s.files), files(s.all_files));
    let (bytes, all_bytes) = (text::size((s.bytes + s.part).min(s.all_bytes)), text::size(s.all_bytes));
    // Nobody knows how long the difficult ones take.
    let mut second = match left {
        _ if s.waiting => waiting(),
        _ if s.again => t!("Now the files that take longer.", "Jetzt kommen die Dateien, die länger brauchen."),
        Some(left) => time(left),
        None => String::new(),
    };
    if s.problems > 0 {
        let n = text::number(s.problems);
        second += if second.is_empty() { "" } else { " " };
        second += &t!("Not readable so far: {n}.", "Bisher nicht lesbar: {n}.");
    }
    t!("{done} of {all}, {bytes} of {all_bytes}", "{done} von {all}, {bytes} von {all_bytes}") + "\n" + &second + "\n" + &squeezed(&s.current, LINE)
}

/// Takes something out of the middle if it is too long for one line.
fn squeezed(path: &str, most: usize) -> String {
    let all: Vec<char> = path.chars().collect();
    if all.len() <= most {
        return path.into();
    }
    let start = most / 3;
    let end = all.len() - (most - start - 1);
    all[..start].iter().chain(['…'].iter()).chain(&all[end..]).collect()
}

/// Remembers how much was done at which time.
#[derive(Default)]
struct Speed(VecDeque<(Instant, u64)>);

impl Speed {
    fn time_left(&mut self, s: &Status, now: Instant) -> Option<Duration> {
        if s.counting {
            return None;
        }
        self.0.push_back((now, s.done));
        while self.0.front().is_some_and(|(t, _)| now - *t > MEASURED) {
            self.0.pop_front();
        }
        let (start, before) = *self.0.front()?;
        let (passed, done) = (now - start, s.done.saturating_sub(before));
        if passed < AT_FIRST || done == 0 {
            return None;
        }
        let seconds = s.all.saturating_sub(s.done) as f64 / done as f64 * passed.as_secs_f64();
        Some(Duration::from_secs_f64(seconds.min(1e9)))
    }
}

fn time(left: Duration) -> String {
    let minutes = left.as_secs().div_ceil(60);
    let (hours, days) = ((minutes + 30) / 60, (minutes + 720) / 1440);
    match minutes {
        0 | 1 => t!("Less than a minute left.", "Noch weniger als eine Minute."),
        2..90 => t!("About {minutes} minutes left.", "Noch etwa {minutes} Minuten."),
        90..2160 => t!("About {hours} hours left.", "Noch etwa {hours} Stunden."),
        _ => t!("About {days} days left.", "Noch etwa {days} Tage."),
    }
}

// ---- how it ended ----

fn show_end(job: &Job, o: &Outcome, s: &Status) -> Next {
    const FOLDER: i32 = CHOICE;
    const REPORT: i32 = CHOICE + 1;
    const AGAIN: i32 = CHOICE + 2;
    const OTHER: i32 = CHOICE + 3;
    let (name, folder) = (&job.name, o.folder.display());
    let (n, done, all) = (files(o.files), text::number(o.files), files(s.all_files));
    let bytes = text::size(o.bytes);
    let go_on = || (AGAIN, t!("Go on", "Weitermachen"), String::new());
    let retry = || (AGAIN, t!("Try again", "Noch einmal versuchen"), String::new());
    let other = || (OTHER, t!("Choose another folder", "Anderen Ordner auswählen"), String::new());
    let report = || (REPORT, t!("Open the report", "Bericht öffnen"), String::new());
    let so_far = match s.all_files {
        // If the drive is not there any more, nobody knows how much there is.
        0 => String::new(),
        n if n == s.files => t!(
            "All files are done. Only resource forks may be missing, a second part of some old Mac files. ",
            "Alle Dateien sind fertig. Es fehlen höchstens noch Resource Forks, ein zweiter Teil mancher alten Mac-Dateien. ",
        ),
        _ => t!("{done} of {all} are done. ", "{done} von {all} sind fertig. "),
    };
    let mut later = so_far.clone();
    if o.report.is_some() && s.files != s.all_files {
        later += &t!("The others are listed in the report. ", "Die übrigen stehen im Bericht. ");
    }
    later += &t!(
        "To go on later, choose \"Copy everything\" and the same folder again.",
        "Später geht es weiter, wenn wieder „Alles sichern“ und derselbe Ordner gewählt wird.",
    );
    let mut d = Dialog { warning: true, is_over: true, ..Dialog::default() };
    match &o.end {
        End::Done => {
            let is_complete = o.problems.is_empty();
            d.warning = !is_complete || o.doubt.is_some();
            d.headline = if !is_complete {
                t!("Copied, but not completely", "Gesichert, aber nicht vollständig")
            } else if o.doubt.is_some() {
                t!("Copied, but maybe not completely", "Gesichert, aber vielleicht nicht vollständig")
            } else {
                t!("Everything is copied", "Alles ist gesichert")
            };
            d.text = t!(
                "{n}, {bytes}, are now in\n{folder}\n\nEvery copy was read again and compared.",
                "{n}, {bytes}, liegen jetzt in\n{folder}\n\nJede Kopie wurde noch einmal gelesen und verglichen.",
            );
            if !is_complete {
                let n = text::number(o.problems.len() as u64);
                d.text += "\n\n";
                d.text += &if o.problems.len() == 1 {
                    t!("One file or folder could only be copied in part or not at all.", "Eine Datei oder ein Ordner ließ sich nicht oder nur zum Teil kopieren.")
                } else {
                    t!("{n} files or folders could only be copied in part or not at all.", "{n} Dateien oder Ordner ließen sich nicht oder nur zum Teil kopieren.")
                };
                if o.report.is_some() {
                    d.text += &t!(" The report says which.", " Welche, steht im Bericht.");
                } else {
                    const MOST: usize = 8;
                    o.problems.iter().take(MOST).for_each(|p| d.text += &format!("\n{}", describe(p)));
                    d.text += if o.problems.len() > MOST { "\n…" } else { "" };
                }
            }
            if let Some(doubt) = &o.doubt {
                d.text += &format!("\n\n{doubt}");
            }
            if o.folder.file_name().is_some_and(|f| f.to_string_lossy() != *name && f.to_string_lossy().ends_with(')')) {
                d.text += &t!(
                    "\n\nThe folder still has this name because another program is using it. You can rename it now.",
                    "\n\nDer Ordner heißt noch so, weil ein anderes Programm ihn verwendet. Er lässt sich jetzt umbenennen.",
                );
            }
            d.choices.push((FOLDER, t!("Open the folder", "Ordner öffnen"), String::new()));
            if o.report.is_some() {
                d.choices.push(report());
            }
            if !is_complete {
                d.choices.reverse();
            }
        }
        // Nothing has happened yet.
        End::Stopped if s.counting => return Next::Nothing,
        End::Stopped => {
            d.warning = false;
            d.headline = t!("Stopped", "Angehalten");
            d.text = later;
            d.choices.push(go_on());
        }
        End::SourceGone => {
            d.headline = t!("{name} does not respond any more", "{name} antwortet nicht mehr");
            d.text = t!("The drive may have been unplugged, or it is failing. ", "Vielleicht wurde das Laufwerk abgezogen, oder es ist defekt. ") + &later;
            d.choices.push(retry());
        }
        End::TargetGone => {
            d.headline = t!("The folder for the copies cannot be reached any more", "Der Ordner für die Kopien ist nicht mehr erreichbar");
            d.text = format!("{folder}\n\n{later}");
            d.choices.push(retry());
        }
        End::Full => {
            d.headline = t!("There is no space left", "Es ist kein Platz mehr");
            d.text = so_far + &t!(
                "Make some space on the drive the copies are on, then it can go on.",
                "Wenn auf dem Laufwerk mit den Kopien wieder Platz ist, geht es weiter.",
            );
            d.choices.push(go_on());
        }
        End::NoRoom { needed, free } => {
            let (needed, free) = (text::size(*needed), text::size(*free));
            d.headline = t!("There is not enough space", "Der Platz reicht nicht");
            d.text = t!("{needed} are needed, but only {free} are free there.", "Gebraucht werden {needed}, dort sind aber nur {free} frei.");
            d.choices.push(other());
        }
        End::Inside => {
            d.headline = t!("This folder is on the Mac drive itself", "Dieser Ordner liegt auf dem Mac-Laufwerk selbst");
            d.text = t!("Choose a folder on another drive.", "Bitte einen Ordner auf einem anderen Laufwerk auswählen.");
            d.choices.push(other());
        }
        End::Refused(e) => {
            d.headline = t!("Nothing can be stored in this folder", "In diesem Ordner lässt sich nichts speichern");
            d.text = text::error(e);
            d.choices.push(other());
        }
        End::Unreadable(e) => {
            d.headline = t!("{name} cannot be read", "{name} lässt sich nicht lesen");
            d.text = text::error(e);
            d.choices.push(retry());
        }
    }
    let is_done = matches!(o.end, End::Done);
    if o.report.is_some() && !is_done {
        d.choices.push(report());
    }
    loop {
        match d.show_beside() {
            FOLDER => dialog::open(&o.folder.to_string_lossy()),
            REPORT => {
                dialog::open(&o.report.as_deref().unwrap_or(Path::new("")).to_string_lossy());
                // After a look at it, the user can still go on.
                if !is_done {
                    continue;
                }
            }
            AGAIN => return Next::Again,
            OTHER => return Next::OtherFolder,
            _ => {}
        }
        return Next::Nothing;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dates_of_backups() {
        assert!(is_date("2024-05-31-120000"));
        for other in ["2024-05-31", "2019-05-01 Urlaub", "2024-05-31-120000.inProgress", "Latest", ""] {
            assert!(!is_date(other), "{other}");
        }
    }

    #[test]
    fn backups_are_found() {
        let root = std::env::temp_dir().join(format!("hfsdrive-backups-{}", std::process::id()));
        for folder in ["Backups.backupdb/Mac/2019-02-01-080000", "Backups.backupdb/Mac/2018-12-24-080000", "Backups.backupdb/Mac/Latest", "2024-05-31-120000", "Fotos"] {
            std::fs::create_dir_all(root.join(folder)).unwrap();
        }
        let names = |on| backups(&root, on).iter().map(|p| p.file_name().unwrap().to_str().unwrap().to_owned()).collect::<Vec<_>>();
        assert_eq!(names(false), ["2018-12-24-080000", "2019-02-01-080000"]);
        assert_eq!(names(true).last().unwrap(), "2024-05-31-120000");
        assert!(has_more(&root));
        for folder in ["Fotos", "2024-05-31-120000"] {
            std::fs::remove_dir(root.join(folder)).unwrap();
        }
        std::fs::write(root.join("tmbootpicker.efi"), "").unwrap();
        assert!(!has_more(&root));
        std::fs::remove_dir_all(root).unwrap();
    }

    /// Both use what is going on right now, so they cannot run at the same time.
    #[test]
    fn news_while_copying() {
        a_mac_changes_the_backup_meanwhile();
        damage_can_turn_out_at_any_time();
    }

    fn a_mac_changes_the_backup_meanwhile() {
        let progress = Arc::new(Progress::default());
        *CURRENT.lock().unwrap() = Some(("Backup".into(), progress.clone()));
        on_change("Something else");
        assert_eq!(progress.why_doubt(), None);
        on_change("Backup");
        assert!(progress.why_doubt().is_some());
        CURRENT.lock().unwrap().take();
        on_change("Backup");
    }

    fn damage_can_turn_out_at_any_time() {
        let entry = |key: &str| Entry {
            key: key.into(),
            letter: Some('X'),
            label: key.into(),
            size: 0,
            image: false,
            external: true,
            locked: false,
            write: false,
            apfs: false,
            state: State::Ready(Some(ReadOnly::Requested)),
            hint: String::new(),
        };
        let (before, during, never) = (entry("7.1"), entry("7.2"), entry("7.3"));
        // Between the click and the start of the copy.
        on_damage(&before);
        assert!(has_gaps(&before) && !has_gaps(&during));
        let progress = Arc::new(Progress::default());
        *CURRENT.lock().unwrap() = Some((during.label.clone(), progress.clone()));
        on_damage(&never);
        assert_eq!(progress.why_doubt(), None);
        on_damage(&during);
        assert_eq!(progress.why_doubt(), Some(about_gaps(&during)));
        // The list of files can turn out to be damaged as well after the last changes were already lost.
        let older = Entry { state: State::Ready(Some(ReadOnly::ChangesLost)), ..during.clone() };
        on_damage(&older);
        assert_eq!(progress.why_doubt(), Some(about_gaps(&older)));
        assert!(has_gaps(&older) && about_gaps(&older) != about_gaps(&during));
        CURRENT.lock().unwrap().take();
        let damaged = Entry { state: State::Ready(Some(ReadOnly::ListDamaged)), ..entry("7.4") };
        assert!(has_gaps(&damaged));
    }

    #[test]
    fn long_paths_lose_their_middle() {
        assert_eq!(squeezed("kurz\\a.txt", 20), "kurz\\a.txt");
        let long = squeezed("Fotos\\Sommer 2019 am Meer\\Handy\\IMG_0001.jpg", 24);
        assert_eq!((long.chars().count(), &*long), (24, "Fotos\\So…dy\\IMG_0001.jpg"));
        assert_eq!(squeezed(&"😀".repeat(30), 10).chars().count(), 10);
    }

    #[test]
    fn the_time_that_is_left() {
        let (start, mut speed) = (Instant::now(), Speed::default());
        let mut at = |seconds: u64, done: u64| {
            let s = Status { done, all: 1000, ..Status::default() };
            speed.time_left(&s, start + Duration::from_secs(seconds)).map(|d| d.as_secs())
        };
        // Nobody can know it after a moment.
        assert_eq!((at(0, 0), at(5, 50)), (None, None));
        assert_eq!(at(10, 100), Some(90));
        // It has become slower, and after a while only that counts.
        assert_eq!(at(60, 200), Some(240));
        assert_eq!(at(120, 260), Some(740));
        assert_eq!(at(180, 260), None);
    }

    #[test]
    fn the_window_keeps_its_size() {
        let some = Status { files: 3, all_files: 1234, bytes: 1 << 20, all_bytes: 1 << 30, current: "a\\b.txt".into(), ..Status::default() };
        for s in [Status { counting: true, ..Status::default() }, Status::default(), Status { problems: 2, ..some.clone() }, Status { again: true, ..some.clone() }, Status { counting: true, waiting: true, ..Status::default() }, some] {
            for left in [None, Some(Duration::from_secs(5000))] {
                assert_eq!(progress_text(&s, left).matches('\n').count(), 2, "{s:?}");
            }
        }
    }
}
