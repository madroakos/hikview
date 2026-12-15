//! Windows platform: Media Foundation, D3D11, WASAPI, DPAPI and the native window.

use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};
use windows::Win32::System::JobObjects::*;
use windows::Win32::System::Threading::GetCurrentProcess;

mod aac;
mod audio;
pub mod gui;
mod sink;
mod store;
mod video;

pub use aac::Aac;
pub use audio::Audio;
pub use sink::Sink;

/// Puts this process in a job that kills child processes (ffplay fallbacks) when HikView exits.
pub fn init() {
    unsafe {
        let Ok(job) = CreateJobObjectW(None, None) else {
            return;
        };
        let mut info = JOBOBJECT_EXTENDED_LIMIT_INFORMATION::default();
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let _ = SetInformationJobObject(
            job,
            JobObjectExtendedLimitInformation,
            &info as *const _ as _,
            size_of_val(&info) as u32,
        );
        let _ = AssignProcessToJobObject(job, GetCurrentProcess());
        // the handle stays open for the life of the process on purpose
    }
}

pub fn session_init() {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    video::mf_startup();
}

pub fn run_with_ui(f: impl FnOnce() + Send + 'static) {
    f();
}
