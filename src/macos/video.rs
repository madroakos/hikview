//! macOS decoding: whole pictures -> CMSampleBuffer -> AVSampleBufferDisplayLayer.

use crate::frames::{Frame, Params};
use crate::player::log;
use block2::RcBlock;
use objc2::rc::Retained;
use objc2::runtime::NSObjectProtocol;
use objc2::sel;
use objc2_av_foundation::{
    AVQueuedSampleBufferRendering, AVQueuedSampleBufferRenderingStatus,
    AVSampleBufferVideoRenderer, AVVideoPerformanceMetrics,
};
use objc2_core_foundation::{CFBoolean, CFMutableDictionary, CFRetained, CFString, kCFBooleanTrue};
use objc2_core_media::{
    CMBlockBuffer, CMClock, CMFormatDescription, CMSampleBuffer, CMSampleTimingInfo,
    CMVideoFormatDescriptionCreateFromH264ParameterSets,
    CMVideoFormatDescriptionCreateFromHEVCParameterSets, kCMBlockBufferAssureMemoryNowFlag,
    kCMSampleAttachmentKey_DisplayImmediately, kCMSampleAttachmentKey_NotSync, kCMTimeInvalid,
};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::rc::Rc;
use std::sync::mpsc;
use std::time::Duration;

/// Failures in a row, each within HEALTHY frames of the last, before a stream counts as unplayable.
const MAX_FAILURES: u32 = 5;
/// Decode errors arrive some frames late, so a few accepted frames prove nothing.
const HEALTHY: u32 = 50;

/// Apple: "This object allows you to safely enqueue sample buffers from a background thread."
pub struct Renderer(Retained<AVSampleBufferVideoRenderer>);

// SAFETY: that sentence is the reason a session thread may keep and use this renderer.
unsafe impl Send for Renderer {}

impl Renderer {
    pub(super) fn new(renderer: Retained<AVSampleBufferVideoRenderer>) -> Renderer {
        Renderer(renderer)
    }
}

pub struct Video {
    renderer: Renderer,
    h265: bool,
    format: Option<CFRetained<CMFormatDescription>>,
    params: Option<Rc<Params>>,
    enqueued: u64,
    failures: u32,
    since_flush: u32,
}

impl Video {
    pub fn new(h265: bool, renderer: Renderer) -> Video {
        Video {
            renderer,
            h265,
            format: None,
            params: None,
            enqueued: 0,
            failures: 0,
            since_flush: 0,
        }
    }

    /// Shows one whole picture. `Ok(false)` means the decoder was flushed and needs a keyframe.
    pub fn frame(&mut self, frame: &Frame) -> Result<bool, String> {
        // SAFETY: every call is a property read on the renderer.
        let failing = unsafe {
            let renderer: &AVSampleBufferVideoRenderer = &self.renderer.0;
            renderer.status() == AVQueuedSampleBufferRenderingStatus::Failed
                || renderer.requiresFlushToResumeDecoding()
        };
        if failing {
            // SAFETY: only a failed renderer is asked for its error.
            let reason = unsafe { self.renderer.0.error() }
                .map(|e| e.localizedDescription().to_string())
                .unwrap_or_default();
            log(&format!("video decoder failed ({reason}); flushing"));
            self.failures = if self.since_flush < HEALTHY {
                self.failures + 1
            } else {
                1
            };
            self.since_flush = 0;
            if self.failures >= MAX_FAILURES {
                return Err(format!("macOS can't play this stream ({reason})"));
            }
            // SAFETY: flush is the documented way out of Failed/requiresFlushToResumeDecoding.
            unsafe { AVQueuedSampleBufferRendering::flush(&*self.renderer.0) };
            if !frame.key {
                return Ok(false);
            }
        }
        self.ensure_format(&frame.params)?;
        let format = self.format.as_ref().expect("a format was built");
        let sample = make_sample(frame, format)?;
        // SAFETY: the renderer is built to accept enqueues from this thread.
        unsafe { AVQueuedSampleBufferRendering::enqueueSampleBuffer(&*self.renderer.0, &sample) };
        self.enqueued += 1;
        self.since_flush += 1;
        Ok(true)
    }

    /// Frames actually displayed, or frames accepted when the metrics API is not there (before 14.4).
    pub fn frames(&self) -> u64 {
        let renderer = &self.renderer.0;
        if !renderer.respondsToSelector(sel!(loadVideoPerformanceMetricsWithCompletionHandler:)) {
            return self.enqueued;
        }
        let (tx, rx) = mpsc::channel();
        let block = RcBlock::new(move |metrics: *mut AVVideoPerformanceMetrics| {
            let shown = if metrics.is_null() {
                None
            } else {
                // SAFETY: the completion handler passes a live metrics object.
                unsafe {
                    let metrics = &*metrics;
                    Some(metrics.totalNumberOfFrames() - metrics.numberOfDroppedFrames())
                }
            };
            let _ = tx.send(shown);
        });
        // SAFETY: the block only sends an integer; AVFoundation keeps its own copy of it.
        unsafe { renderer.loadVideoPerformanceMetricsWithCompletionHandler(&block) };
        match rx.recv_timeout(Duration::from_secs(1)) {
            Ok(Some(shown)) => shown.max(0) as u64,
            _ => self.enqueued,
        }
    }

    fn ensure_format(&mut self, params: &Rc<Params>) -> Result<(), String> {
        let unchanged = self
            .params
            .as_ref()
            .is_some_and(|old| Rc::ptr_eq(old, params) || params_equal(old, params));
        if !unchanged {
            self.format = Some(make_format(self.h265, params)?);
        }
        self.params = Some(Rc::clone(params));
        Ok(())
    }
}

fn params_equal(a: &Params, b: &Params) -> bool {
    a.vps == b.vps && a.sps == b.sps && a.pps == b.pps
}

fn make_format(h265: bool, params: &Params) -> Result<CFRetained<CMFormatDescription>, String> {
    let mut sets: Vec<&[u8]> = Vec::new();
    if h265 {
        sets.extend(params.vps.iter().map(Vec::as_slice));
    }
    sets.extend(params.sps.iter().map(Vec::as_slice));
    sets.extend(params.pps.iter().map(Vec::as_slice));
    let pointers: Vec<NonNull<u8>> = sets
        .iter()
        .map(|set| NonNull::new(set.as_ptr() as *mut u8).unwrap())
        .collect();
    let sizes: Vec<usize> = sets.iter().map(|set| set.len()).collect();
    let count = sets.len();
    let pointers = NonNull::new(pointers.as_ptr() as *mut NonNull<u8>).unwrap();
    let sizes = NonNull::new(sizes.as_ptr() as *mut usize).unwrap();
    let mut raw: *const CMFormatDescription = std::ptr::null();
    let out = NonNull::new(&mut raw as *mut *const CMFormatDescription).unwrap();
    // SAFETY: pointers/sizes describe `count` parameter sets that outlive the call.
    let status = unsafe {
        if h265 {
            CMVideoFormatDescriptionCreateFromHEVCParameterSets(
                None, count, pointers, sizes, 4, None, out,
            )
        } else {
            CMVideoFormatDescriptionCreateFromH264ParameterSets(
                None, count, pointers, sizes, 4, out,
            )
        }
    };
    if status != 0 {
        return Err(format!(
            "{} format description: OSStatus {status}",
            if h265 { "HEVC" } else { "H.264" }
        ));
    }
    let raw = NonNull::new(raw as *mut CMFormatDescription)
        .ok_or("format description was not returned")?;
    // SAFETY: the constructor returns a +1 reference.
    Ok(unsafe { CFRetained::from_raw(raw) })
}

fn make_sample(
    frame: &Frame,
    format: &CMFormatDescription,
) -> Result<CFRetained<CMSampleBuffer>, String> {
    let len = frame.data.len();
    let mut raw: *mut CMBlockBuffer = std::ptr::null_mut();
    // SAFETY: CoreMedia allocates `len` bytes; the output pointer is valid.
    let status = unsafe {
        CMBlockBuffer::create_with_memory_block(
            None,
            std::ptr::null_mut(),
            len,
            None,
            std::ptr::null(),
            0,
            len,
            kCMBlockBufferAssureMemoryNowFlag,
            NonNull::new(&mut raw).unwrap(),
        )
    };
    if status != 0 {
        return Err(format!("sample buffer allocation: OSStatus {status}"));
    }
    // SAFETY: the constructor returns a +1 reference to the block buffer it allocated.
    let block = unsafe { CFRetained::from_raw(NonNull::new(raw).unwrap()) };
    // SAFETY: the block buffer owns len bytes and the frame data is that long.
    let status = unsafe {
        CMBlockBuffer::replace_data_bytes(
            NonNull::new(frame.data.as_ptr() as *mut c_void).unwrap(),
            &block,
            0,
            len,
        )
    };
    if status != 0 {
        return Err(format!("sample buffer copy: OSStatus {status}"));
    }
    // SAFETY: kCMTimeInvalid is an immutable constant.
    let invalid = unsafe { kCMTimeInvalid };
    // SAFETY: the host clock is always available; its current time is the packet's arrival time.
    let now = unsafe { CMClock::host_time_clock().time() };
    let timing = CMSampleTimingInfo {
        duration: invalid,
        presentationTimeStamp: now,
        decodeTimeStamp: invalid,
    };
    let sizes = [len];
    let mut raw: *mut CMSampleBuffer = std::ptr::null_mut();
    // SAFETY: one sample, one timing entry, one size entry, all consistent with the block buffer.
    let status = unsafe {
        CMSampleBuffer::create_ready(
            None,
            Some(&block),
            Some(format),
            1,
            1,
            &timing,
            1,
            sizes.as_ptr(),
            NonNull::new(&mut raw).unwrap(),
        )
    };
    if status != 0 {
        return Err(format!("sample buffer creation: OSStatus {status}"));
    }
    // SAFETY: the constructor returns a +1 reference.
    let sample = unsafe { CFRetained::from_raw(NonNull::new(raw).unwrap()) };
    // SAFETY: a one-sample buffer has one attachment dictionary when created on demand.
    let attachments = unsafe { sample.sample_attachments_array(true) }
        .ok_or("sample buffer has no attachments")?;
    let dict = unsafe { &*(attachments.value_at_index(0) as *const CFMutableDictionary) };
    mark(dict, unsafe { kCMSampleAttachmentKey_DisplayImmediately });
    if !frame.key {
        mark(dict, unsafe { kCMSampleAttachmentKey_NotSync });
    }
    Ok(sample)
}

fn mark(dict: &CFMutableDictionary, key: &CFString) {
    // SAFETY: the dictionary is the sample buffer's own mutable attachment dictionary, and the
    // constant is CFBooleanTrue.
    unsafe {
        let value = kCFBooleanTrue.unwrap() as *const CFBoolean as *const c_void;
        CFMutableDictionary::set_value(Some(dict), key as *const CFString as *const c_void, value);
    }
}
