//! Command line and background service.

use hfsdrive::drive::Drive;
use hfsdrive::manager::{FakeDisk, Manager};
use hfsdrive::protocol::{CheckEnd, Entry, PIPE, Password, Reply, Request};
use hfsdrive::settings::Settings;
use hfsdrive::win::{self, wide};
use hfsdrive::{check, log, pipe, report, service, t, text};
use hfsplus::any::{Container, FileSystem};
use hfsplus::device::{BlockDevice, FileDevice, SubDevice};
use hfsplus::image::Image;
use hfsplus::partition;
use std::path::Path;
use std::ptr::null;
use std::sync::Arc;
use windows_sys::Win32::System::Console::*;
use windows_sys::Win32::System::Registry::HKEY_CURRENT_USER;
use windows_sys::Win32::System::Threading::*;

type Failure = Box<dyn std::error::Error>;

fn usage() -> String {
    t!(
        "hfsdrive list                    shows all Mac drives
hfsdrive eject E:                ejects a drive
hfsdrive write E: on             allows writing to a drive (or: off)
hfsdrive check E:                looks for errors on a drive, without changing anything
hfsdrive unlock NAME             asks for the password of an encrypted drive
hfsdrive mount IMAGE E: [--write]
                                 opens a disk image or a backup on a NAS until it is ejected
hfsdrive report                  shows a report that helps to find an error
Add --force to go on although files are open.",
        "hfsdrive list                    zeigt alle Mac-Laufwerke
hfsdrive eject E:                wirft ein Laufwerk aus
hfsdrive write E: on             erlaubt Schreiben auf ein Laufwerk (oder: off)
hfsdrive check E:                sucht Fehler auf einem Laufwerk, ohne etwas zu ändern
hfsdrive unlock NAME             fragt nach dem Passwort eines verschlüsselten Laufwerks
hfsdrive mount ABBILD E: [--write]
                                 öffnet ein Abbild oder ein Backup auf einem NAS, bis es ausgeworfen wird
hfsdrive report                  zeigt einen Bericht, der beim Finden von Fehlern hilft
Mit --force geht es auch weiter, wenn noch Dateien geöffnet sind.",
    )
}

fn letter(s: &str) -> Result<char, Failure> {
    match s.trim_end_matches('\\').trim_end_matches(':').as_bytes() {
        [c] if c.is_ascii_alphabetic() => Ok(c.to_ascii_uppercase() as char),
        _ => Err(t!("{s} is not a drive letter", "{s} ist kein Laufwerksbuchstabe").into()),
    }
}

fn event_name(letter: char) -> Vec<u16> {
    wide(format!("Local\\HfsDrive-{letter}"))
}

/// Reads a password without showing it. It can also come from another program.
fn read_password() -> Result<Password, Failure> {
    let mut line = String::with_capacity(1024);
    unsafe {
        let (input, mut mode) = (GetStdHandle(STD_INPUT_HANDLE), 0);
        let is_console = GetConsoleMode(input, &mut mode) != 0;
        if is_console {
            eprint!("{} ", t!("Password:", "Passwort:"));
            SetConsoleMode(input, mode & !ENABLE_ECHO_INPUT);
        }
        let read = std::io::stdin().read_line(&mut line);
        if is_console {
            SetConsoleMode(input, mode);
            eprintln!();
        }
        read?;
    }
    line.truncate(line.trim_end_matches(['\r', '\n']).len());
    Ok(Password::new(line))
}

fn wrong_password() -> String {
    t!("The password is wrong.", "Das Passwort ist falsch.")
}

/// Passes a wrong password on in the language of the user.
fn unlocked<T>(r: hfsplus::Result<T>) -> Result<T, Failure> {
    r.map_err(|e| match e {
        hfsplus::Error::WrongPassword => wrong_password().into(),
        e => e.into(),
    })
}

/// The disk in an image. Only images without anything around it can be written to.
fn open_disk(image: &Path, write: bool) -> Result<Arc<dyn BlockDevice>, Failure> {
    if write {
        return Ok(Arc::new(FileDevice::open(image, true)?));
    }
    let image = Image::open(image)?;
    if let Err(hfsplus::Error::Encrypted) = image.disk() {
        unlocked(image.unlock(read_password()?.text()))?;
    }
    Ok(image.disk()?)
}

/// Opens the first volume on a disk that is meant for the user.
fn open_volume(dev: Arc<dyn BlockDevice>, write: bool) -> Result<FileSystem, Failure> {
    let nothing = || t!("There is no Mac volume in this file.", "In dieser Datei ist kein Mac-Volume.");
    let parts = partition::scan(&*dev)?;
    let part = parts.iter().find(|p| p.content.is_readable()).ok_or_else(nothing)?;
    if !Container::is_in(part) {
        return Ok(FileSystem::open_volume(Arc::new(SubDevice::new(dev, part.offset, part.len)), write)?);
    }
    let container = Container::open(dev, part)?;
    let (number, _) = container.volumes().into_iter().find(|v| v.1.is_some()).ok_or_else(nothing)?;
    let key = match container.open_volume(number, None, write) {
        Err(hfsplus::Error::Encrypted) => container.unlock(number, read_password()?.text()),
        done => return Ok(done?),
    };
    Ok(container.open_volume(number, Some(&unlocked(key)?), write)?)
}

/// Opens a disk image without the background service.
fn mount(image: &str, letter: char, write: bool) -> Result<(), Failure> {
    log::catch_crashes();
    let dev = open_disk(Path::new(image), write)?;
    let sector = dev.sector_size();
    let drive = Drive::mount(open_volume(dev, write)?, letter, sector, false)?;
    let state = match drive.read_only() {
        None => t!("reading and writing", "Lesen und Schreiben"),
        Some(_) => t!("reading only", "nur Lesen"),
    };
    println!("{letter}: {state}");
    unsafe {
        let stop = win::Owned::check(CreateEventW(null(), 1, 0, event_name(letter).as_ptr()))?;
        WaitForSingleObject(stop.0, INFINITE);
    }
    drive.eject()?;
    Ok(())
}

/// Ejects an image that was opened with [`mount`].
fn eject_image(letter: char) -> bool {
    unsafe {
        win::Owned::check(OpenEventW(EVENT_MODIFY_STATE, 0, event_name(letter).as_ptr()))
            .is_ok_and(|stop| SetEvent(stop.0) != 0)
    }
}

/// Does what the service does, but with disk images and in the foreground. For trying things out.
fn serve(images: &[&str]) -> Result<(), Failure> {
    log::catch_crashes();
    let manager = Manager::new(Settings::new(HKEY_CURRENT_USER, "Software\\HFS Drive Test"), false);
    for i in images {
        manager.add(i.to_string(), Box::new(FakeDisk(i.into())));
    }
    let server = manager.clone();
    std::thread::spawn(move || pipe::serve(server, PIPE));
    // Ends together with the program that has started this one.
    let mut line = String::new();
    while std::io::stdin().read_line(&mut line)? > 0 {
        match line.trim().split_once(' ') {
            Some(("add", i)) => _ = manager.add(i.to_string(), Box::new(FakeDisk(i.into()))),
            Some(("remove", i)) => manager.remove(i),
            _ => {}
        }
        line.clear();
    }
    manager.stop();
    Ok(())
}

fn list() -> Result<Vec<Entry>, Failure> {
    Ok(pipe::list(PIPE).map_err(|_| text::no_service())?.entries)
}

/// Drives can be named by letter, or by the number used inside the program. Those without a letter
/// have only their name.
fn find(name: &str) -> Result<Entry, Failure> {
    let wanted = letter(name).ok();
    list()?
        .into_iter()
        .find(|e| e.key == name || wanted.is_some() && e.letter == wanted || e.letter.is_none() && e.label == name)
        .ok_or_else(|| t!("{name} is not a Mac drive.", "{name} ist kein Mac-Laufwerk.").into())
}

fn ask(request: Request) -> Result<(), Failure> {
    match pipe::ask(PIPE, &request).map_err(|_| text::no_service())? {
        Reply::Done => Ok(()),
        Reply::DoneStillConnected => {
            println!("{}", t!("Windows still uses the disk.", "Windows verwendet den Datenträger noch."));
            Ok(())
        }
        Reply::InUse(n) => Err(text::files_open(n).into()),
        Reply::NeedsAdmin => {
            Err(t!("Only an administrator can do this.", "Das kann nur ein Administrator.").into())
        }
        Reply::Unknown => Err(t!("The drive is no longer there.", "Das Laufwerk ist nicht mehr da.").into()),
        Reply::WrongPassword => Err(wrong_password().into()),
        Reply::Failed(m) => Err(m.into()),
    }
}

/// Shows what a check has found.
fn look_for_errors(key: &str) -> Result<(), Failure> {
    let report = match pipe::check(PIPE, key, |_, _| true).map_err(|_| text::no_service())? {
        CheckEnd::Done(report) => report,
        CheckEnd::Disturbed => return Err(t!("Too much on the drive has changed meanwhile. Try again when nothing is being copied to it.", "Auf dem Laufwerk hat sich inzwischen zu viel geändert. Bitte noch einmal versuchen, wenn nichts mehr darauf kopiert wird.").into()),
        CheckEnd::Failed(m) => return Err(t!("The drive could not be checked: {m}", "Das Laufwerk ließ sich nicht prüfen: {m}").into()),
        CheckEnd::Stopped | CheckEnd::Closed | CheckEnd::Unknown => {
            return Err(t!("The drive is not open any more.", "Das Laufwerk ist nicht mehr geöffnet.").into());
        }
    };
    println!("{}", check::amount(&report));
    if report.is_fine() {
        println!("{}", t!("No errors were found.", "Keine Fehler gefunden."));
    }
    for (problem, found) in &report.problems {
        println!("{}", check::describe(*problem, found.count));
        found.names.iter().for_each(|n| println!("    {n}"));
    }
    if report.has_damage() { Err(t!("The drive is damaged.", "Das Laufwerk ist beschädigt.").into()) } else { Ok(()) }
}

fn run(args: &[&str]) -> Result<(), Failure> {
    let force = args.contains(&"--force");
    let args: Vec<&str> = args.iter().copied().filter(|a| *a != "--force").collect();
    match args[..] {
        ["service"] => Ok(service::run()?),
        ["service", "install"] => Ok(service::install()?),
        ["service", "stop"] => Ok(service::stop(false)?),
        ["service", "remove"] => Ok(service::stop(true)?),
        ["serve", ref images @ ..] => serve(images),
        ["mount", image, l] => mount(image, letter(l)?, false),
        ["mount", image, l, "--write"] => mount(image, letter(l)?, true),
        ["list"] => {
            for e in list()? {
                println!("{}  {}  {}\n    {}", text::name(&e), text::size(e.size), text::state(&e), text::explanation(&e));
            }
            Ok(())
        }
        ["report"] => {
            print!("{}", report::text(&["only the symbol next to the clock knows them".into()]));
            Ok(())
        }
        ["eject", name] => {
            if letter(name).is_ok_and(eject_image) {
                return Ok(());
            }
            ask(Request::Eject { key: find(name)?.key, force })
        }
        ["write", name, on @ ("on" | "off")] => {
            let key = find(name)?.key;
            ask(Request::Write { key: key.clone(), on: on == "on", force })?;
            println!("{}", text::explanation(&find(&key)?));
            Ok(())
        }
        ["check", name] => look_for_errors(&find(name)?.key),
        ["unlock", name] => {
            let key = find(name)?.key;
            ask(Request::Unlock { key: key.clone(), password: read_password()? })?;
            let e = find(&key)?;
            println!("{}  {}\n    {}", text::name(&e), text::state(&e), text::explanation(&e));
            Ok(())
        }
        _ => Err(usage().into()),
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(|s| s.as_str()).collect();
    if let Err(e) = run(&args) {
        eprintln!("{e}");
        std::process::exit(1);
    }
}
