//! Camera audio (16-bit mono PCM from G.711) through WASAPI; Windows resamples to the device format.

use windows::Win32::Media::Audio::*;
use windows::Win32::System::Com::{CLSCTX_ALL, CoCreateInstance};

pub struct Audio {
    client: IAudioClient,
    render: IAudioRenderClient,
    rate: u32,
}

impl Audio {
    pub fn new(rate: u32) -> Result<Audio, String> {
        let err = |e: windows::core::Error| format!("audio: {}", e.message());
        unsafe {
            let en: IMMDeviceEnumerator =
                CoCreateInstance(&MMDeviceEnumerator, None, CLSCTX_ALL).map_err(err)?;
            let dev = en.GetDefaultAudioEndpoint(eRender, eConsole).map_err(err)?;
            let client: IAudioClient = dev.Activate(CLSCTX_ALL, None).map_err(err)?;
            let fmt = WAVEFORMATEX {
                wFormatTag: WAVE_FORMAT_PCM as u16,
                nChannels: 1,
                nSamplesPerSec: rate,
                nAvgBytesPerSec: rate * 2,
                nBlockAlign: 2,
                wBitsPerSample: 16,
                cbSize: 0,
            };
            client
                .Initialize(
                    AUDCLNT_SHAREMODE_SHARED,
                    AUDCLNT_STREAMFLAGS_AUTOCONVERTPCM | AUDCLNT_STREAMFLAGS_SRC_DEFAULT_QUALITY,
                    2_000_000, // 200 ms buffer
                    0,
                    &fmt,
                    None,
                )
                .map_err(err)?;
            let render = client.GetService().map_err(err)?;
            client.Start().map_err(err)?;
            Ok(Audio {
                client,
                render,
                rate,
            })
        }
    }

    pub fn play(&self, pcm: &[i16]) {
        unsafe {
            let (Ok(size), Ok(pad)) =
                (self.client.GetBufferSize(), self.client.GetCurrentPadding())
            else {
                return;
            };
            if pad > self.rate * 3 / 10 {
                return; // keep delay under ~300 ms: drop rather than fall behind
            }
            let n = (size - pad).min(pcm.len() as u32);
            if n == 0 {
                return;
            }
            if let Ok(p) = self.render.GetBuffer(n) {
                std::ptr::copy_nonoverlapping(pcm.as_ptr(), p as *mut i16, n as usize);
                let _ = self.render.ReleaseBuffer(n, 0);
            }
        }
    }
}

impl Drop for Audio {
    fn drop(&mut self) {
        unsafe {
            let _ = self.client.Stop();
        }
    }
}
