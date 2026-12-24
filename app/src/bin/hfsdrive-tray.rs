//! The symbol next to the clock.
#![windows_subsystem = "windows"]

use hfsdrive::rights;
use hfsdrive::tray::{Call, run};

fn main() {
    hfsdrive::log::to_file(hfsdrive::log::file_of_user());
    hfsdrive::log::catch_panics();
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    let call = Call::parse(&args);
    // The setup waits until this has ended, so it is not left to another copy.
    if call != Call::Quit {
        match rights::hand_over(&args) {
            Ok(true) => return,
            Ok(false) => {}
            Err(e) => hfsdrive::log!("this program keeps its administrator rights: {e}"),
        }
    }
    if let Err(e) = run(call) {
        hfsdrive::log!("the symbol could not be shown: {e}");
    }
}
