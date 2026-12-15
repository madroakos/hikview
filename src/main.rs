#![windows_subsystem = "windows"]
#![cfg_attr(not(any(target_os = "windows", target_os = "macos")), allow(dead_code))]
// the macOS main window, and with it player::play, arrives in a later change
#![cfg_attr(target_os = "macos", allow(dead_code))]

mod aac;
mod depack;
#[cfg(not(windows))]
mod frames;
mod net;
mod settings;

#[cfg(windows)]
#[path = "windows/mod.rs"]
mod platform;

#[cfg(target_os = "macos")]
#[path = "macos/mod.rs"]
mod platform;

#[cfg(any(windows, target_os = "macos"))]
mod player;

#[cfg(any(windows, target_os = "macos"))]
fn main() {
    platform::init();
    let a: Vec<String> = std::env::args().collect();
    // Developer check: `hikview --play-file clip.h264` plays a raw stream through the same output path.
    if a.len() == 3 && a[1] == "--play-file" {
        platform::run_with_ui(move || {
            let r = player::play_file(&a[2]);
            player::log(&format!("{r:?}"));
            std::process::exit(if r.is_ok() { 0 } else { 1 });
        });
    }
    platform::gui::run();
}

#[cfg(not(any(windows, target_os = "macos")))]
fn main() {
    eprintln!("HikView runs on Windows and macOS.");
    std::process::exit(1);
}
