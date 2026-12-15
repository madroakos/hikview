//! Camera output on Windows: a Media Foundation + D3D11 window, or ffplay after a GPU failure.

use super::video::{self, Video};
use crate::depack::Packet;
use crate::player::{Rect, log};
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use windows::Win32::Foundation::{HWND, RECT};

/// H.265 with neither Windows' HEVC decoder nor ffplay: the GUI offers fixes.
pub const ERR_NO_HEVC: &str = "This camera sends H.265, which this PC can't decode.";

enum Output {
    Native(HWND, Video),
    Ffplay(Child),
}

pub struct Sink {
    out: Output,
    h265: bool,
    title: String,
    size: (i32, i32),
    on_top: bool,
    pos: Option<Rect>,
}

impl Sink {
    pub fn open(
        h265: bool,
        title: &str,
        size: (i32, i32),
        on_top: bool,
        pos: Option<Rect>,
    ) -> Result<Sink, String> {
        let why = if video::find_decoder(h265).is_none() {
            "no Windows decoder installed".to_string()
        } else {
            let hwnd = video::create_window(
                title,
                size.0,
                size.1,
                on_top,
                pos.map(|r| RECT {
                    left: r.left,
                    top: r.top,
                    right: r.right,
                    bottom: r.bottom,
                }),
            )?;
            match Video::new(hwnd, h265) {
                Ok(v) => {
                    return Ok(Sink {
                        out: Output::Native(hwnd, v),
                        h265,
                        title: title.to_string(),
                        size,
                        on_top,
                        pos,
                    });
                }
                Err(e) => {
                    video::close_window(hwnd);
                    e
                }
            }
        };
        fallback(h265, title, on_top, size, pos, &why)
    }

    pub fn alive(&mut self) -> bool {
        match &mut self.out {
            Output::Native(h, _) => video::pump(*h),
            Output::Ffplay(c) => matches!(c.try_wait(), Ok(None)),
        }
    }

    pub fn begin(&mut self, title: &str) {
        self.set_title(title);
    }

    pub fn set_title(&mut self, title: &str) {
        self.title = title.to_string();
        if let Output::Native(h, _) = &self.out {
            video::set_title(*h, title);
        }
    }

    pub fn video(&mut self, annexb: &[u8], _at: Packet) -> Result<(), String> {
        if annexb.is_empty() {
            return Ok(());
        }
        match &mut self.out {
            Output::Native(_, v) => {
                let Err(why) = v.decode(annexb) else {
                    return Ok(());
                };
                if self.alive() {
                    *self = fallback(
                        self.h265,
                        &self.title,
                        self.on_top,
                        self.size,
                        self.pos,
                        &why,
                    )?;
                }
            }
            Output::Ffplay(c) => {
                let fed = c.stdin.as_mut().unwrap().write_all(annexb);
                if fed.is_err() && self.alive() {
                    return Err("player closed".into());
                }
            }
        }
        Ok(())
    }

    pub fn rect(&mut self) -> Option<Rect> {
        let r = match &self.out {
            Output::Native(h, _) => video::normal_rect(*h),
            Output::Ffplay(_) => None,
        };
        if let Some(r) = r {
            self.pos = Some(Rect {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            });
        }
        self.pos
    }

    pub fn frames(&self) -> Option<u64> {
        match &self.out {
            Output::Native(_, v) => Some(v.frames),
            Output::Ffplay(_) => None,
        }
    }
}

impl Drop for Sink {
    fn drop(&mut self) {
        match &mut self.out {
            Output::Native(h, _) => video::close_window(*h),
            Output::Ffplay(c) => {
                let _ = c.kill();
            }
        }
    }
}

/// ffplay.exe next to hikview.exe, else on PATH.
fn ffplay_path() -> Option<PathBuf> {
    let local = std::env::current_exe().ok()?.with_file_name("ffplay.exe");
    if local.exists() {
        return Some(local);
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|d| d.join("ffplay.exe"))
        .find(|p| p.exists())
}

fn fallback(
    h265: bool,
    title: &str,
    on_top: bool,
    size: (i32, i32),
    pos: Option<Rect>,
    why: &str,
) -> Result<Sink, String> {
    let Some(exe) = ffplay_path() else {
        if h265 {
            return Err(ERR_NO_HEVC.into());
        }
        return Err(format!(
            "Windows can't play this H.264 stream ({why}). Put ffplay.exe next to hikview.exe to play it with FFmpeg instead."
        ));
    };
    log(&format!("{title}: falling back to ffplay ({why})"));
    // same window size/place as the native window; otherwise ffplay opens at the video's own size,
    // which for HD can be larger than the screen (title bar off-screen)
    let (w, h, left, top) = match pos {
        Some(p) => (
            (p.right - p.left - 16).max(160),
            (p.bottom - p.top - 39).max(120),
            Some(p.left + 8),
            Some(p.top + 31),
        ),
        None => (size.0, size.1, None, None),
    };
    let geo: Vec<String> = [
        ("-x", Some(w)),
        ("-y", Some(h)),
        ("-left", left),
        ("-top", top),
    ]
    .into_iter()
    .filter_map(|(k, v)| v.map(|v| [k.to_string(), v.to_string()]))
    .flatten()
    .collect();
    let ff_title = format!("{title} (ffplay)");
    let mut args = vec![
        "-hide_banner",
        "-loglevel",
        "quiet",
        "-fflags",
        "nobuffer",
        "-flags",
        "low_delay",
        "-framedrop",
        "-autoexit",
        "-window_title",
        &ff_title,
    ];
    args.extend(geo.iter().map(String::as_str));
    if on_top {
        args.push("-alwaysontop");
    }
    // -framerate 60: raw streams carry no timestamps; a high nominal rate shows each frame on arrival
    args.extend([
        "-f",
        if h265 { "hevc" } else { "h264" },
        "-framerate",
        "60",
        "-i",
        "pipe:0",
    ]);
    let child = Command::new(exe)
        .args(args)
        .stdin(Stdio::piped())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(0x0800_0000 | 0x0000_4000) // CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS
        .spawn()
        .map_err(|e| format!("could not start ffplay: {e}"))?;
    Ok(Sink {
        out: Output::Ffplay(child),
        h265,
        title: title.to_string(),
        size,
        on_top,
        pos,
    })
}
