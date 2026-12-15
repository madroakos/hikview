//! macOS camera output: an AppKit window showing whole pictures from `frames::Assembler`.

use super::video::Video;
use super::window::{self, Handle};
use crate::depack::Packet;
use crate::frames::Assembler;
use crate::player::Rect;
use objc2::rc::autoreleasepool;

pub struct Sink {
    handle: Handle,
    assembler: Assembler,
    video: Video,
}

impl Sink {
    pub fn open(
        h265: bool,
        title: &str,
        size: (i32, i32),
        on_top: bool,
        pos: Option<Rect>,
    ) -> Result<Sink, String> {
        let (handle, renderer) = window::open(title, size, on_top, pos)?;
        Ok(Sink {
            handle,
            assembler: Assembler::new(h265),
            video: Video::new(h265, renderer),
        })
    }

    pub fn alive(&mut self) -> bool {
        !self.handle.closed()
    }

    pub fn begin(&mut self, title: &str) {
        self.handle.set_title(title);
        self.assembler.begin();
    }

    pub fn set_title(&mut self, title: &str) {
        self.handle.set_title(title);
    }

    pub fn video(&mut self, annexb: &[u8], at: Packet) -> Result<(), String> {
        autoreleasepool(|_| {
            let mut flushed = false; // one packet can complete several pictures
            for frame in self.assembler.push(annexb, at) {
                if flushed && !frame.key {
                    continue;
                }
                flushed = !self.video.frame(&frame)?;
                if flushed {
                    self.assembler.need_key();
                }
            }
            Ok(())
        })
    }

    pub fn rect(&mut self) -> Option<Rect> {
        self.handle.rect()
    }

    pub fn frames(&self) -> Option<u64> {
        Some(autoreleasepool(|_| self.video.frames()))
    }
}
