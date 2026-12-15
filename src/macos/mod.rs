//! macOS platform: AppKit windows, AVFoundation decoding, and the app run loop.

use objc2::MainThreadMarker;
use objc2_app_kit::{NSApplication, NSApplicationActivationPolicy};

mod aac;
mod audio;
mod sink;
#[allow(dead_code)] // used by the login dialog, which arrives with the main window
mod store;
mod video;
mod window;

pub use aac::Aac;
pub use audio::Audio;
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

pub mod gui {
    pub fn run() {
        eprintln!("HikView: the macOS main window is not built yet.");
        std::process::exit(1);
    }
}
