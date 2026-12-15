//! macOS camera audio (16-bit mono PCM) through an AudioQueue; the queue resamples to the device.

use objc2_audio_toolbox::{
    AudioQueueAllocateBuffer, AudioQueueBufferRef, AudioQueueDispose, AudioQueueEnqueueBuffer,
    AudioQueueNewOutput, AudioQueueRef, AudioQueueStart, AudioQueueStop,
};
use objc2_core_audio_types::{
    AudioStreamBasicDescription, kAudioFormatFlagIsPacked, kAudioFormatFlagsNativeEndian,
    kAudioFormatLinearPCM, kLinearPCMFormatFlagIsSignedInteger,
};
use std::ffi::c_void;
use std::ptr::NonNull;
use std::sync::{Arc, Mutex, MutexGuard};

/// A packet takes a whole buffer (up to 100 ms), however short it is: enough for 300 ms of 10 ms packets.
const BUFFERS: usize = 32;

struct Pool {
    free: Vec<usize>,
    queued: Vec<u32>,
    queued_samples: usize,
}

impl Pool {
    fn lock(pool: &Mutex<Pool>) -> MutexGuard<'_, Pool> {
        pool.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn reserve(&mut self, samples: usize) -> Option<usize> {
        let index = self.free.pop()?;
        self.queued[index] = samples as u32;
        self.queued_samples += samples;
        Some(index)
    }

    fn release(&mut self, index: usize) {
        self.queued_samples -= std::mem::take(&mut self.queued[index]) as usize;
        self.free.push(index);
    }
}

pub struct Audio {
    queue: AudioQueueRef,
    buffers: Vec<AudioQueueBufferRef>,
    chunk: usize,
    max_queued: usize,
    pool: Arc<Mutex<Pool>>,
}

impl Audio {
    pub fn new(rate: u32) -> Result<Audio, String> {
        let rate = rate.max(1);
        let mut format = AudioStreamBasicDescription {
            mSampleRate: rate as f64,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kLinearPCMFormatFlagIsSignedInteger
                | kAudioFormatFlagIsPacked
                | kAudioFormatFlagsNativeEndian,
            mBytesPerPacket: 2,
            mFramesPerPacket: 1,
            mBytesPerFrame: 2,
            mChannelsPerFrame: 1,
            mBitsPerChannel: 16,
            mReserved: 0,
        };
        let pool = Arc::new(Mutex::new(Pool {
            free: (0..BUFFERS).rev().collect(),
            queued: vec![0; BUFFERS],
            queued_samples: 0,
        }));
        let mut queue: AudioQueueRef = std::ptr::null_mut();
        // SAFETY: format outlives the call and pool outlives the queue, which keeps only this pointer.
        let status = unsafe {
            AudioQueueNewOutput(
                NonNull::from(&mut format),
                Some(callback),
                Arc::as_ptr(&pool) as *mut c_void,
                None,
                None,
                0,
                NonNull::new(&mut queue).unwrap(),
            )
        };
        if status != 0 {
            return Err(format!("audio queue: OSStatus {status}"));
        }
        let chunk = (rate as usize / 10 * 2).max(2);
        let mut audio = Audio {
            queue,
            buffers: Vec::with_capacity(BUFFERS),
            chunk,
            max_queued: rate as usize * 3 / 10,
            pool,
        };
        for index in 0..BUFFERS {
            let mut buffer: AudioQueueBufferRef = std::ptr::null_mut();
            // SAFETY: the queue is live and the output pointer is valid.
            let status = unsafe {
                AudioQueueAllocateBuffer(queue, chunk as u32, NonNull::new(&mut buffer).unwrap())
            };
            if status != 0 {
                return Err(format!("audio buffer: OSStatus {status}"));
            }
            // SAFETY: this buffer is freshly allocated and unqueued, so writing its data is exclusive.
            unsafe { (*buffer).mUserData = index as *mut c_void };
            audio.buffers.push(buffer);
        }
        // SAFETY: the queue is fully set up, and a null start time is allowed.
        let status = unsafe { AudioQueueStart(queue, std::ptr::null()) };
        if status != 0 {
            return Err(format!("audio queue start: OSStatus {status}"));
        }
        Ok(audio)
    }

    pub fn play(&self, pcm: &[i16]) {
        if pcm.is_empty() {
            return;
        }
        if Pool::lock(&self.pool).queued_samples > self.max_queued {
            return; // keep delay under ~300 ms: drop rather than fall behind
        }
        for part in pcm.chunks(self.chunk / 2) {
            // Not held across the enqueue: the queue's own thread takes this lock in `callback`.
            let Some(index) = Pool::lock(&self.pool).reserve(part.len()) else {
                break;
            };
            let buffer = self.buffers[index];
            // SAFETY: this buffer is reserved, has `chunk` bytes of storage, and belongs to this queue.
            let status = unsafe {
                std::ptr::copy_nonoverlapping(
                    part.as_ptr(),
                    (*buffer).mAudioData.as_ptr() as *mut i16,
                    part.len(),
                );
                (*buffer).mAudioDataByteSize = size_of_val(part) as u32;
                AudioQueueEnqueueBuffer(self.queue, buffer, 0, std::ptr::null())
            };
            if status != 0 {
                Pool::lock(&self.pool).release(index);
                break;
            }
        }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        // SAFETY: after a synchronous stop and dispose no callback can touch the pool, which drops next.
        unsafe {
            AudioQueueStop(self.queue, true);
            AudioQueueDispose(self.queue, true);
        }
    }
}

unsafe extern "C-unwind" fn callback(
    user: *mut c_void,
    _queue: AudioQueueRef,
    buffer: AudioQueueBufferRef,
) {
    if user.is_null() || buffer.is_null() {
        return;
    }
    // SAFETY: `user` is the pool that `Audio` keeps alive for as long as the queue exists.
    let pool = unsafe { &*(user as *const Mutex<Pool>) };
    // SAFETY: the queue passes back a buffer this module allocated and tagged with its slot.
    let index = unsafe { (*buffer).mUserData as usize };
    Pool::lock(pool).release(index);
}
