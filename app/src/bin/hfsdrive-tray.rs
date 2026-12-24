//! The symbol next to the clock.
#![windows_subsystem = "windows"]

use hfsdrive::tray::{Call, run};

fn main() {
    hfsdrive::log::to_file(hfsdrive::log::file_of_user());
    hfsdrive::log::catch_panics();
    let args: Vec<String> = std::env::args().skip(1).collect();
    if let Err(e) = run(Call::parse(&args)) {
        hfsdrive::log!("the symbol could not be shown: {e}");
    }
}
