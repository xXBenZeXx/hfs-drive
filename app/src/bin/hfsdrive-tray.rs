//! The symbol next to the clock.
#![windows_subsystem = "windows"]

use hfsdrive::tray::{Call, run};

fn main() {
    let dir = std::env::var_os("LOCALAPPDATA").unwrap_or_default();
    hfsdrive::log::to_file(std::path::Path::new(&dir).join("HFS Drive").join("log.txt"));
    hfsdrive::log::catch_panics();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(Call::parse(&args)) {
        hfsdrive::log!("the symbol could not be shown: {e}");
    }
}
