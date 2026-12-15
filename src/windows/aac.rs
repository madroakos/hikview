//! Windows' AAC decoder (Media Foundation): access units -> 16-bit mono PCM.

use super::video::find_mft;
use crate::aac::Config;
use std::mem::ManuallyDrop;
use windows::Win32::Media::MediaFoundation::*;

pub struct Aac {
    dec: IMFTransform,
    cfg: Config,
    chans: u32,
    pub rate: u32,
    out_size: u32,
}

impl Aac {
    pub fn new(cfg: Config) -> Result<Aac, String> {
        let err = |e: windows::core::Error| format!("AAC decoder: {}", e.message());
        let dec = find_mft(
            MFT_CATEGORY_AUDIO_DECODER,
            MFMediaType_Audio,
            MFAudioFormat_AAC,
        )
        .ok_or("Windows has no AAC decoder")?;
        let (rate, chans) = (cfg.rate, cfg.chans);
        unsafe {
            let t = MFCreateMediaType().map_err(err)?;
            t.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Audio)
                .map_err(err)?;
            t.SetGUID(&MF_MT_SUBTYPE, &MFAudioFormat_AAC).map_err(err)?;
            t.SetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND, rate)
                .map_err(err)?;
            t.SetUINT32(&MF_MT_AUDIO_NUM_CHANNELS, chans).map_err(err)?;
            t.SetUINT32(&MF_MT_AAC_PAYLOAD_TYPE, 0).map_err(err)?; // raw access units
            t.SetUINT32(&MF_MT_AAC_AUDIO_PROFILE_LEVEL_INDICATION, 0xFE)
                .map_err(err)?;
            // HEAACWAVEINFO after WAVEFORMATEX: payload type, profile, struct type, reserved (12 bytes), then the ASC
            let mut ud = vec![0u8; 12];
            ud[2..4].copy_from_slice(&0xFEu16.to_le_bytes());
            ud.extend_from_slice(&cfg.asc);
            t.SetBlob(&MF_MT_USER_DATA, &ud).map_err(err)?;
            dec.SetInputType(0, &t, 0).map_err(err)?;
            let mut a = Aac {
                dec,
                chans,
                rate,
                cfg,
                out_size: 0,
            };
            a.set_output()?;
            let _ = a.dec.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            Ok(a)
        }
    }

    /// Picks 16-bit PCM output (again after the decoder reports a format change).
    fn set_output(&mut self) -> Result<(), String> {
        unsafe {
            for i in 0.. {
                let Ok(o) = self.dec.GetOutputAvailableType(0, i) else {
                    break;
                };
                if o.GetGUID(&MF_MT_SUBTYPE).ok() == Some(MFAudioFormat_PCM)
                    && o.GetUINT32(&MF_MT_AUDIO_BITS_PER_SAMPLE).ok() == Some(16)
                {
                    self.dec
                        .SetOutputType(0, &o, 0)
                        .map_err(|e| format!("AAC decoder: {}", e.message()))?;
                    self.rate = o
                        .GetUINT32(&MF_MT_AUDIO_SAMPLES_PER_SECOND)
                        .unwrap_or(self.rate);
                    self.chans = o
                        .GetUINT32(&MF_MT_AUDIO_NUM_CHANNELS)
                        .unwrap_or(self.chans)
                        .max(1);
                    self.out_size = self
                        .dec
                        .GetOutputStreamInfo(0)
                        .map_or(0, |i| i.cbSize)
                        .max(16384);
                    return Ok(());
                }
            }
        }
        Err("AAC decoder has no 16-bit output".into())
    }

    /// Decodes one RTP payload; appends mono PCM to `pcm`.
    pub fn feed(&mut self, payload: &[u8], pcm: &mut Vec<i16>) {
        for au in self.cfg.aus(payload) {
            self.decode(au, pcm);
        }
    }

    pub fn decode(&mut self, au: &[u8], pcm: &mut Vec<i16>) {
        unsafe {
            let Ok(buf) = MFCreateMemoryBuffer(au.len() as u32) else {
                return;
            };
            let mut p = std::ptr::null_mut();
            if buf.Lock(&mut p, None, None).is_err() {
                return;
            }
            std::ptr::copy_nonoverlapping(au.as_ptr(), p, au.len());
            let _ = buf.Unlock();
            let _ = buf.SetCurrentLength(au.len() as u32);
            let Ok(s) = MFCreateSample() else { return };
            let _ = s.AddBuffer(&buf);
            if self.dec.ProcessInput(0, &s, 0).is_err() {
                return; // corrupt or unexpected frame: skip it
            }
            loop {
                let (Ok(os), Ok(ob)) = (MFCreateSample(), MFCreateMemoryBuffer(self.out_size))
                else {
                    return;
                };
                let _ = os.AddBuffer(&ob);
                let mut out = [MFT_OUTPUT_DATA_BUFFER {
                    dwStreamID: 0,
                    pSample: ManuallyDrop::new(Some(os)),
                    dwStatus: 0,
                    pEvents: ManuallyDrop::new(None),
                }];
                let mut status = 0;
                let r = self.dec.ProcessOutput(0, &mut out, &mut status);
                drop(ManuallyDrop::take(&mut out[0].pSample));
                drop(ManuallyDrop::take(&mut out[0].pEvents));
                match r {
                    Err(e) if e.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                        if self.set_output().is_err() {
                            return;
                        }
                        continue;
                    }
                    Err(_) => return, // needs more input
                    Ok(()) => {}
                }
                let (mut q, mut len) = (std::ptr::null_mut(), 0u32);
                if ob.Lock(&mut q, None, Some(&mut len)).is_ok() {
                    let s = std::slice::from_raw_parts(q as *const i16, len as usize / 2);
                    match self.chans {
                        1 => pcm.extend_from_slice(s),
                        n => {
                            pcm.extend(s.chunks_exact(n as usize).map(|f| {
                                (f.iter().map(|&x| x as i32).sum::<i32>() / n as i32) as i16
                            }))
                        }
                    }
                    let _ = ob.Unlock();
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Decodes a real AAC clip (ffmpeg-made, ADTS framing stripped) through Windows' decoder.
    #[test]
    fn decodes_aac_with_windows() {
        let Ok(adts) = std::fs::read(std::env::var("HIKVIEW_AAC_TEST").unwrap_or_default()) else {
            eprintln!("skipped: set HIKVIEW_AAC_TEST to an ADTS .aac file");
            return;
        };
        super::super::video::mf_startup();
        let (prof, fi, ch) = (
            (adts[2] >> 6) + 1,
            (adts[2] >> 2) & 0xF,
            ((adts[2] & 1) << 2) | (adts[3] >> 6),
        );
        let asc = (((prof as u16) << 11) | ((fi as u16) << 7) | ((ch as u16) << 3)).to_be_bytes();
        let rate = [
            96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000,
        ][fi as usize];
        let cfg = Config {
            asc: asc.to_vec(),
            rate,
            chans: ch as u32,
            size_len: 13,
            index_len: 3,
        };
        let mut a = Aac::new(cfg).unwrap();
        let (mut i, mut pcm) = (0, vec![]);
        while i + 7 <= adts.len() {
            let len = (((adts[i + 3] & 3) as usize) << 11)
                | ((adts[i + 4] as usize) << 3)
                | (adts[i + 5] as usize >> 5);
            let hl = if adts[i + 1] & 1 == 1 { 7 } else { 9 };
            a.decode(&adts[i + hl..i + len], &mut pcm);
            i += len;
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
