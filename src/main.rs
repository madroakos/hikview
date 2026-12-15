#![windows_subsystem = "windows"]

mod aac;
mod audio;
mod depack;
mod gui;
mod hevc;
mod lav;
mod net;
mod pacer;
mod player;
mod settings;
mod store;
mod video;

fn main() {
    player::init_job();
    let a: Vec<String> = std::env::args().collect();
    // Developer check: `hikview --play-file clip.h264` plays a raw stream through the same output path.
    if a.len() == 3 && a[1] == "--play-file" {
        let r = player::play_file(&a[2]);
        player::log(&format!("{r:?}"));
        std::process::exit(if r.is_ok() { 0 } else { 1 });
    }
    gui::run();
}
