//! macOS AAC decoding (AudioConverter): access units -> 16-bit mono PCM.

use crate::aac::Config;
use objc2_audio_toolbox::{
    AudioConverterDispose, AudioConverterFillComplexBuffer, AudioConverterNew, AudioConverterRef,
    AudioConverterSetProperty, kAudioConverterDecompressionMagicCookie,
};
use objc2_core_audio_types::{
    AudioBuffer, AudioBufferList, AudioStreamBasicDescription, AudioStreamPacketDescription,
    kAudioFormatFlagIsPacked, kAudioFormatFlagsNativeEndian, kAudioFormatLinearPCM,
    kAudioFormatMPEG4AAC, kLinearPCMFormatFlagIsSignedInteger,
};
use std::ffi::c_void;
use std::ptr::NonNull;

/// Enough output room for one AAC access unit (HE-AAC can produce 2048 frames).
const MAX_FRAMES: usize = 2048;
/// A private status that means "no more input for this call", not a decoder failure.
const NOTHING_MORE: i32 = 0x686b_7621;

pub struct Aac {
    conv: AudioConverterRef,
    cfg: Config,
    pub rate: u32,
}

impl Aac {
    pub fn new(cfg: Config) -> Result<Aac, String> {
        let rate = cfg.rate;
        let mut src = AudioStreamBasicDescription {
            mSampleRate: rate as f64,
            mFormatID: kAudioFormatMPEG4AAC,
            mFormatFlags: 0,
            mBytesPerPacket: 0,
            mFramesPerPacket: 1024,
            mBytesPerFrame: 0,
            mChannelsPerFrame: cfg.chans,
            mBitsPerChannel: 0,
            mReserved: 0,
        };
        let mut dst = AudioStreamBasicDescription {
            mSampleRate: rate as f64,
            mFormatID: kAudioFormatLinearPCM,
            mFormatFlags: kLinearPCMFormatFlagIsSignedInteger
                | kAudioFormatFlagIsPacked
                | kAudioFormatFlagsNativeEndian,
            mBytesPerPacket: 2 * cfg.chans,
            mFramesPerPacket: 1,
            mBytesPerFrame: 2 * cfg.chans,
            mChannelsPerFrame: cfg.chans,
            mBitsPerChannel: 16,
            mReserved: 0,
        };
        let mut conv: AudioConverterRef = std::ptr::null_mut();
        // SAFETY: both descriptions are valid, and the converter copies the formats it is given.
        let status = unsafe {
            AudioConverterNew(
                NonNull::from(&mut src),
                NonNull::from(&mut dst),
                NonNull::new(&mut conv).unwrap(),
            )
        };
        if status != 0 {
            return Err(format!("AAC decoder: OSStatus {status}"));
        }
        let cookie = es_descriptor(&cfg.asc);
        // SAFETY: the cookie outlives the call and the converter copies it.
        let status = unsafe {
            AudioConverterSetProperty(
                conv,
                kAudioConverterDecompressionMagicCookie,
                cookie.len() as u32,
                NonNull::new(cookie.as_ptr() as *mut c_void).unwrap(),
            )
        };
        if status != 0 {
            // SAFETY: this converter was created above and nothing else owns it.
            unsafe { AudioConverterDispose(conv) };
            return Err(format!("AAC decoder: OSStatus {status}"));
        }
        Ok(Aac { conv, cfg, rate })
    }

    /// Decodes one RTP payload; appends mono PCM to `pcm`.
    pub fn feed(&mut self, payload: &[u8], pcm: &mut Vec<i16>) {
        for au in self.cfg.aus(payload) {
            self.decode(au, pcm);
        }
    }

    fn decode(&mut self, au: &[u8], pcm: &mut Vec<i16>) {
        if au.is_empty() {
            return;
        }
        let chans = self.cfg.chans;
        let mut out = vec![0i16; MAX_FRAMES * chans as usize];
        let mut list = AudioBufferList {
            mNumberBuffers: 1,
            mBuffers: [AudioBuffer {
                mNumberChannels: chans,
                mDataByteSize: (out.len() * 2) as u32,
                mData: out.as_mut_ptr() as *mut c_void,
            }],
        };
        let mut input = Input {
            data: au.as_ptr(),
            len: au.len() as u32,
            description: AudioStreamPacketDescription {
                mStartOffset: 0,
                mVariableFramesInPacket: 0,
                mDataByteSize: au.len() as u32,
            },
            provided: false,
            chans,
        };
        let mut frames = MAX_FRAMES as u32;
        // SAFETY: `input` and its bytes stay put for the call, and the converter copies what it keeps.
        let status = unsafe {
            AudioConverterFillComplexBuffer(
                self.conv,
                Some(input_data),
                &mut input as *mut Input as *mut c_void,
                NonNull::new(&mut frames).unwrap(),
                NonNull::new(&mut list).unwrap(),
                std::ptr::null_mut(),
            )
        };
        if status != 0 && status != NOTHING_MORE {
            return; // corrupt unit: skip it
        }
        let samples = &out[..(frames as usize * chans as usize).min(out.len())];
        pcm.extend(
            samples
                .chunks_exact(chans as usize)
                .map(|frame| (frame.iter().map(|&s| s as i32).sum::<i32>() / chans as i32) as i16),
        );
    }
}

impl Drop for Aac {
    fn drop(&mut self) {
        // SAFETY: the converter is live and owned by this value.
        unsafe { AudioConverterDispose(self.conv) };
    }
}

struct Input {
    data: *const u8,
    len: u32,
    description: AudioStreamPacketDescription,
    provided: bool,
    chans: u32,
}

unsafe extern "C-unwind" fn input_data(
    _converter: AudioConverterRef,
    packets: NonNull<u32>,
    data: NonNull<AudioBufferList>,
    descriptions: *mut *mut AudioStreamPacketDescription,
    user: *mut c_void,
) -> i32 {
    // SAFETY: `user` is the `Input` this module passed to FillComplexBuffer for this call.
    let input = unsafe { &mut *(user as *mut Input) };
    if input.provided {
        // SAFETY: the converter hands a writable packet count to its input callback.
        unsafe { *packets.as_ptr() = 0 };
        return NOTHING_MORE;
    }
    input.provided = true;
    // SAFETY: the converter owns these writable outputs, and the access unit outlives this call.
    unsafe {
        *packets.as_ptr() = 1;
        let list = data.as_ptr();
        (*list).mNumberBuffers = 1;
        (*list).mBuffers[0] = AudioBuffer {
            mNumberChannels: input.chans,
            mDataByteSize: input.len,
            mData: input.data as *mut c_void,
        };
        if !descriptions.is_null() {
            *descriptions = &mut input.description;
        }
    }
    0
}

/// The MPEG-4 ES descriptor AudioConverter wants as a decompression magic cookie (ISO 14496-1):
/// ES_Descriptor -> DecoderConfigDescriptor (MPEG-4 audio, stream type 5) -> DecoderSpecificInfo
/// holding the AudioSpecificConfig, followed by an SLConfigDescriptor.
fn es_descriptor(asc: &[u8]) -> Vec<u8> {
    let specific = descriptor(0x05, asc);
    let config = [
        &[0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0],
        &specific[..],
    ]
    .concat();
    let decoder = descriptor(0x04, &config);
    let session = descriptor(0x06, &[0x02]);
    descriptor(0x03, &[&[0, 0, 0], &decoder[..], &session[..]].concat())
}

/// Tag, payload length in 7-bit groups (all but the last with the top bit set), payload.
fn descriptor(tag: u8, payload: &[u8]) -> Vec<u8> {
    let mut size = vec![(payload.len() & 0x7f) as u8];
    let mut rest = payload.len() >> 7;
    while rest > 0 {
        size.insert(0, (rest & 0x7f) as u8 | 0x80);
        rest >>= 7;
    }
    [&[tag], &size[..], payload].concat()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn es_descriptor_matches_iso_14496_1() {
        // AudioSpecificConfig 0x12 0x10 is AAC LC, 44.1 kHz, stereo.
        assert_eq!(
            es_descriptor(&[0x12, 0x10]),
            vec![
                0x03, 0x19, 0x00, 0x00, 0x00, 0x04, 0x11, 0x40, 0x15, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x05, 0x02, 0x12, 0x10, 0x06, 0x01, 0x02,
            ]
        );
        assert_eq!(&descriptor(0x05, &[0; 130])[..3], &[0x05, 0x81, 0x02]);
    }

    #[test]
    fn decodes_aac_with_audiotoolbox() {
        let Ok(adts) = std::fs::read(std::env::var("HIKVIEW_AAC_TEST").unwrap_or_default()) else {
            eprintln!("skipped: set HIKVIEW_AAC_TEST to an ADTS .aac file");
            return;
        };
        let (cfg, aus) = crate::aac::parse_adts(&adts);
        let rate = cfg.rate;
        let mut a = Aac::new(cfg).unwrap();
        let mut pcm = vec![];
        for au in aus {
            a.decode(au, &mut pcm);
        }
        let rms =
            (pcm.iter().map(|&x| (x as f64).powi(2)).sum::<f64>() / pcm.len().max(1) as f64).sqrt();
        eprintln!(
            "decoded {} samples at {} Hz, rms {rms:.0}",
            pcm.len(),
            a.rate
        );
        assert!(pcm.len() as u32 > rate * 3 / 2 && rms > 1000.0);
    }
}
