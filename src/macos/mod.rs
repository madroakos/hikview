//! macOS platform: AppKit windows, AVFoundation decoding, and the app run loop.

use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};

mod sink;
mod video;
mod window;

pub use sink::Sink;

pub fn init() {}

pub fn session_init() {}

/// Makes the shared application, starts `f` on its own thread, and runs the event loop on this one.
pub fn run_with_ui(f: impl FnOnce() + Send + 'static) {
    let mtm = MainThreadMarker::new().expect("run_with_ui must be called on the main thread");
    let app = NSApplication::sharedApplication(mtm);
    let _ = app.setActivationPolicy(NSApplicationActivationPolicy::Regular);
    app.activate();
    std::thread::spawn(f);
    app.run();
}

pub struct Audio;

impl Audio {
    pub fn new(_rate: u32) -> Result<Audio, String> {
        Err("audio output is not implemented on macOS yet".into())
    }

    pub fn play(&self, _pcm: &[i16]) {}
}

pub struct Aac {
    pub rate: u32,
}

impl Aac {
    pub fn new(_cfg: crate::aac::Config) -> Result<Aac, String> {
        Err("AAC audio is not implemented on macOS yet".into())
    }

    pub fn feed(&mut self, _payload: &[u8], _out: &mut Vec<i16>) {}
}

pub mod gui {
    pub fn run() {
        eprintln!("HikView: the macOS main window is not built yet.");
        std::process::exit(1);
    }
}
