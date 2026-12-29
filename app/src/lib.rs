//! Shows HFS+ and APFS volumes as drives in Windows Explorer.

#![cfg(windows)]

pub mod check;
pub mod choose;
pub mod copy;
pub mod dialog;
pub mod disk;
pub mod drive;
pub mod explorer;
pub mod forks;
pub mod health;
pub mod log;
pub mod manager;
pub mod mountmgr;
pub mod password;
pub mod pipe;
pub mod protocol;
pub mod report;
pub mod rights;
pub mod save;
pub mod service;
pub mod settings;
pub mod setup;
pub mod split;
pub mod text;
pub mod toast;
pub mod tray;
pub mod update;
pub mod win;
pub mod window;
pub mod winfsp;
