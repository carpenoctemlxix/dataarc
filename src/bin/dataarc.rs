//! DataArc for Windows.
//!
//!     dataarc [--data DIR] [--theme light|dark] [--scale PERCENT] [FILE.sql ...]
#![windows_subsystem = "windows"]

#[path = "../gui/mod.rs"]
mod gui;

use std::path::PathBuf;

fn main() {
    let home = || PathBuf::from(std::env::var_os("USERPROFILE").unwrap_or(".".into()));
    let mut data = std::env::var_os("DATAARC_DATA").map_or_else(|| home().join("DataArc"), PathBuf::from);
    let mut files = Vec::new();
    let mut look = gui::Look { dark: None, scale: 100 };
    let mut args = std::env::args_os().skip(1);
    while let Some(a) = args.next() {
        match a.to_str() {
            Some("--data") => data = args.next().map_or(data, PathBuf::from),
            Some("--theme") => look.dark = args.next().map(|t| t == "dark"),
            Some("--scale") => look.scale = args.next().and_then(|s| s.to_str()?.parse().ok()).unwrap_or(100).clamp(50, 400),
            _ => files.push(PathBuf::from(a)),
        }
    }
    std::process::exit(gui::run(&data, &files, look));
}
