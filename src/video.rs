//! GPU video: Windows' Media Foundation decoder (DXVA, D3D11) -> D3D11 video processor
//! (NV12 -> BGRA, scaling, letterbox) -> a flip-model swap chain in a plain Win32 window.
//! Each camera owns its window, device and decoder on its own thread.

use std::mem::ManuallyDrop;
use std::sync::Once;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Direct3D::*;
use windows::Win32::Graphics::Direct3D11::*;
use windows::Win32::Graphics::Dxgi::Common::*;
use windows::Win32::Graphics::Dxgi::*;
use windows::Win32::Graphics::Gdi::{BLACK_BRUSH, GetStockObject, HBRUSH};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::CoTaskMemFree;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows::core::{HSTRING, Interface, PCWSTR, w};

type R<T> = Result<T, String>;

fn e(ctx: &str) -> impl Fn(windows::core::Error) -> String + '_ {
    move |err| format!("{ctx}: {}", err.message())
}

pub fn mf_startup() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| unsafe {
        let _ = MFStartup(MF_VERSION, MFSTARTUP_LITE);
    });
}

/// Windows' synchronous decoder for H.264 or H.265, if one is installed.
/// (H.265 needs Microsoft's "HEVC Video Extensions".)
pub fn find_decoder(h265: bool) -> Option<IMFTransform> {
    find_mft(
        MFT_CATEGORY_VIDEO_DECODER,
        MFMediaType_Video,
        if h265 {
            MFVideoFormat_HEVC
        } else {
            MFVideoFormat_H264
        },
    )
}

/// The first synchronous local Media Foundation transform that accepts `subtype`.
pub fn find_mft(
    category: windows::core::GUID,
    major: windows::core::GUID,
    subtype: windows::core::GUID,
) -> Option<IMFTransform> {
    let info = MFT_REGISTER_TYPE_INFO {
        guidMajorType: major,
        guidSubtype: subtype,
    };
    unsafe {
        let mut acts: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut n = 0u32;
        MFTEnumEx(
            category,
            MFT_ENUM_FLAG_SYNCMFT | MFT_ENUM_FLAG_LOCALMFT | MFT_ENUM_FLAG_SORTANDFILTER,
            Some(&info),
            None,
            &mut acts,
            &mut n,
        )
        .ok()?;
        if acts.is_null() {
            return None;
        }
        let mut found = None;
        for a in std::slice::from_raw_parts_mut(acts, n as usize) {
            if let Some(act) = a.take() {
                if found.is_none() {
                    found = act.ActivateObject::<IMFTransform>().ok();
                }
            }
        }
        CoTaskMemFree(Some(acts as _));
        found
    }
}

/// Picks NV12 as the decoder's output type and computes the frame size and crop.
fn set_output_type(dec: &IMFTransform) -> R<((u32, u32), RECT)> {
    unsafe {
        for i in 0.. {
            let t = dec
                .GetOutputAvailableType(0, i)
                .map_err(e("no NV12 output"))?;
            if t.GetGUID(&MF_MT_SUBTYPE).ok() != Some(MFVideoFormat_NV12) {
                continue;
            }
            dec.SetOutputType(0, &t, 0).map_err(e("decoder output"))?;
            let fs = t.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let frame = ((fs >> 32) as u32, fs as u32);
            let mut crop = RECT {
                left: 0,
                top: 0,
                right: frame.0 as i32,
                bottom: frame.1 as i32,
            };
            // MFVideoArea: OffsetX(fract u16, value i16), OffsetY(...), Area(cx i32, cy i32)
            let mut a = [0u8; 16];
            if t.GetBlob(&MF_MT_MINIMUM_DISPLAY_APERTURE, &mut a, None)
                .is_ok()
            {
                let (x, y) = (
                    i16::from_le_bytes([a[2], a[3]]) as i32,
                    i16::from_le_bytes([a[6], a[7]]) as i32,
                );
                let (cx, cy) = (
                    i32::from_le_bytes(a[8..12].try_into().unwrap()),
                    i32::from_le_bytes(a[12..16].try_into().unwrap()),
                );
                if cx > 0 && cy > 0 {
                    crop = RECT {
                        left: x,
                        top: y,
                        right: x + cx,
                        bottom: y + cy,
                    };
                }
            }
            return Ok((frame, crop));
        }
    }
    unreachable!()
}

/// Negotiates the decoder's input and output types without needing a GPU.
fn set_types(dec: &IMFTransform, h265: bool) -> R<((u32, u32), RECT)> {
    unsafe {
        let input = MFCreateMediaType().map_err(e("media type"))?;
        input
            .SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
            .map_err(e("media type"))?;
        input
            .SetGUID(
                &MF_MT_SUBTYPE,
                if h265 {
                    &MFVideoFormat_HEVC
                } else {
                    &MFVideoFormat_H264
                },
            )
            .map_err(e("media type"))?;
        if h265 {
            // placeholder size: the real one arrives via MF_E_TRANSFORM_STREAM_CHANGE once the stream is read
            input
                .SetUINT64(&MF_MT_FRAME_SIZE, (1920u64 << 32) | 1080)
                .map_err(e("media type"))?;
        }
        dec.SetInputType(0, &input, 0).map_err(e("decoder input"))?;
        set_output_type(dec)
    }
}

// ───────────────────────────── window ─────────────────────────────

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    unsafe {
        match msg {
            WM_ERASEBKGND => LRESULT(1), // the swap chain paints everything
            WM_LBUTTONDBLCLK => {
                let _ = ShowWindow(
                    hwnd,
                    if IsZoomed(hwnd).as_bool() {
                        SW_RESTORE
                    } else {
                        SW_MAXIMIZE
                    },
                );
                LRESULT(0)
            }
            WM_KEYDOWN if wp.0 == 0x1B => {
                // Esc closes the window
                let _ = DestroyWindow(hwnd);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wp, lp),
        }
    }
}

const CASCADE: i32 = 32;

/// Moves `rc` by (CASCADE, CASCADE), keeping its size, until no taken window's top-left
/// corner is within 24 px of `rc`'s on both axes. Terminates because the corner marches
/// away from every fixed point.
fn cascade_spot(mut rc: RECT, taken: &[RECT]) -> RECT {
    while taken
        .iter()
        .any(|t| (t.left - rc.left).abs() <= 24 && (t.top - rc.top).abs() <= 24)
    {
        rc.left += CASCADE;
        rc.right += CASCADE;
        rc.top += CASCADE;
        rc.bottom += CASCADE;
    }
    rc
}

/// Nudges `rc` off any other visible, non-minimized video window ("HikViewVideo" or
/// ffplay's "SDL_app"), so a second playback opens beside the first instead of on top of it.
pub fn free_spot(rc: RECT, skip: Option<HWND>) -> RECT {
    let mut taken = Vec::new();
    unsafe {
        for class in [w!("HikViewVideo"), w!("SDL_app")] {
            let mut h = FindWindowExW(None, None, class, None).ok();
            while let Some(w) = h {
                if Some(w) != skip && IsWindowVisible(w).as_bool() && !IsIconic(w).as_bool() {
                    let mut r = RECT::default();
                    if GetWindowRect(w, &mut r).is_ok() {
                        taken.push(r);
                    }
                }
                h = FindWindowExW(None, Some(w), class, None).ok();
            }
        }
    }
    cascade_spot(rc, &taken)
}

/// Creates a video window on the calling thread (which must then call `pump`).
/// `pos` is a remembered outer window rect; it is used only if it is still on a monitor.
pub fn create_window(
    title: &str,
    width: i32,
    height: i32,
    topmost: bool,
    pos: Option<RECT>,
) -> R<HWND> {
    static REG: Once = Once::new();
    unsafe {
        let inst: HINSTANCE = GetModuleHandleW(None).map_err(e("GetModuleHandle"))?.into();
        REG.call_once(|| {
            let wc = WNDCLASSEXW {
                cbSize: size_of::<WNDCLASSEXW>() as u32,
                style: CS_DBLCLKS,
                lpfnWndProc: Some(wndproc),
                hInstance: inst,
                hIcon: LoadIconW(Some(inst), PCWSTR(1 as _)).unwrap_or_default(),
                hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
                hbrBackground: HBRUSH(GetStockObject(BLACK_BRUSH).0),
                lpszClassName: w!("HikViewVideo"),
                ..Default::default()
            };
            RegisterClassExW(&wc);
        });
        let mut rc = RECT {
            left: 0,
            top: 0,
            right: width,
            bottom: height,
        };
        let _ = AdjustWindowRect(&mut rc, WS_OVERLAPPEDWINDOW, false);
        let (mut x, mut y) = (CW_USEDEFAULT, CW_USEDEFAULT);
        if let Some(p) = pos.filter(|p| p.right - p.left >= 160 && p.bottom - p.top >= 120) {
            if !windows::Win32::Graphics::Gdi::MonitorFromRect(
                &p,
                windows::Win32::Graphics::Gdi::MONITOR_DEFAULTTONULL,
            )
            .is_invalid()
            {
                (x, y, rc) = (p.left, p.top, p);
            }
        }
        let ex = if topmost {
            WS_EX_TOPMOST
        } else {
            WINDOW_EX_STYLE(0)
        };
        let hwnd = CreateWindowExW(
            ex,
            w!("HikViewVideo"),
            &HSTRING::from(title),
            WS_OVERLAPPEDWINDOW | WS_VISIBLE,
            x,
            y,
            rc.right - rc.left,
            rc.bottom - rc.top,
            None,
            None,
            Some(inst),
            None,
        )
        .map_err(e("CreateWindow"))?;
        // CW_USEDEFAULT (or a remembered rect) can still land on another video window.
        let mut actual = RECT::default();
        if GetWindowRect(hwnd, &mut actual).is_ok() {
            let free = free_spot(actual, Some(hwnd));
            if (free.left, free.top) != (actual.left, actual.top) {
                let _ = SetWindowPos(
                    hwnd,
                    None,
                    free.left,
                    free.top,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                );
            }
        }
        Ok(hwnd)
    }
}

/// Handles pending messages for this thread's windows; false once `hwnd` is closed.
pub fn pump(hwnd: HWND) -> bool {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        IsWindow(Some(hwnd)).as_bool()
    }
}

/// The window's outer rect while it is in its normal (not minimized/maximized) state.
pub fn normal_rect(hwnd: HWND) -> Option<RECT> {
    unsafe {
        if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
            return None;
        }
        let mut r = RECT::default();
        GetWindowRect(hwnd, &mut r).ok()?;
        Some(r)
    }
}

pub fn set_title(hwnd: HWND, title: &str) {
    unsafe {
        let _ = SetWindowTextW(hwnd, &HSTRING::from(title));
    }
}

pub fn close_window(hwnd: HWND) {
    unsafe {
        let _ = DestroyWindow(hwnd);
    }
}

// ───────────────────────────── decoder + renderer ─────────────────────────────

pub struct Video {
    hwnd: HWND,
    _device: ID3D11Device,
    vdev: ID3D11VideoDevice,
    vctx: ID3D11VideoContext,
    swap: IDXGISwapChain1,
    dec: IMFTransform,
    _mgr: IMFDXGIDeviceManager,
    vp: Option<(ID3D11VideoProcessorEnumerator, ID3D11VideoProcessor)>,
    in_views: Vec<(usize, u32, ID3D11VideoProcessorInputView)>,
    out_view: Option<ID3D11VideoProcessorOutputView>,
    frame: (u32, u32),
    crop: RECT,
    client: (u32, u32),
    ts: i64,
    pub frames: u64,
}

impl Video {
    pub fn new(hwnd: HWND, h265: bool) -> R<Video> {
        let dec = find_decoder(h265).ok_or("no Windows decoder for this codec")?;
        unsafe {
            let (mut device, mut ctx) = (None, None);
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_VIDEO_SUPPORT | D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&[
                    D3D_FEATURE_LEVEL_11_1,
                    D3D_FEATURE_LEVEL_11_0,
                    D3D_FEATURE_LEVEL_10_1,
                ]),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut ctx),
            )
            .map_err(e("no GPU video support"))?;
            let (device, ctx): (ID3D11Device, ID3D11DeviceContext) =
                (device.unwrap(), ctx.unwrap());
            // The decoder uses the device from its own threads.
            let _ = ctx
                .cast::<ID3D11Multithread>()
                .map_err(e("multithread"))?
                .SetMultithreadProtected(true);

            let mut token = 0u32;
            let mut mgr = None;
            MFCreateDXGIDeviceManager(&mut token, &mut mgr).map_err(e("device manager"))?;
            let mgr = mgr.unwrap();
            mgr.ResetDevice(&device, token)
                .map_err(e("device manager"))?;

            let attrs = dec.GetAttributes().map_err(e("decoder"))?;
            if attrs.GetUINT32(&MF_SA_D3D11_AWARE).unwrap_or(0) == 0 {
                return Err("decoder cannot use the GPU".into());
            }
            let _ = attrs.SetUINT32(&CODECAPI_AVLowLatencyMode, 1); // emit each frame as soon as it is decoded
            dec.ProcessMessage(MFT_MESSAGE_SET_D3D_MANAGER, mgr.as_raw() as usize)
                .map_err(e("GPU decoding unavailable"))?;

            let (frame, crop) = set_types(&dec, h265)?;

            // GetOutputStreamInfo must come after SetOutputType: the HEVC decoder
            // dereferences its output type there and crashes on a still-null one.
            let info = dec.GetOutputStreamInfo(0).map_err(e("decoder"))?;
            if info.dwFlags & MFT_OUTPUT_STREAM_PROVIDES_SAMPLES.0 as u32 == 0 {
                return Err("decoder does not hand out GPU frames".into());
            }

            let factory: IDXGIFactory2 = device
                .cast::<IDXGIDevice>()
                .and_then(|d| d.GetAdapter())
                .and_then(|a| a.GetParent())
                .map_err(e("DXGI"))?;
            let desc = DXGI_SWAP_CHAIN_DESC1 {
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                BufferCount: 2,
                Scaling: DXGI_SCALING_STRETCH,
                SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                ..Default::default()
            };
            let swap = factory
                .CreateSwapChainForHwnd(&device, hwnd, &desc, None, None)
                .map_err(e("swap chain"))?;
            let _ = factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER);

            let v = Video {
                hwnd,
                vdev: device.cast().map_err(e("video device"))?,
                vctx: ctx.cast().map_err(e("video context"))?,
                _device: device,
                swap,
                dec,
                _mgr: mgr,
                vp: None,
                in_views: vec![],
                out_view: None,
                frame,
                crop,
                client: (0, 0),
                ts: 0,
                frames: 0,
            };
            let _ = v.dec.ProcessMessage(MFT_MESSAGE_NOTIFY_BEGIN_STREAMING, 0);
            let _ = v.dec.ProcessMessage(MFT_MESSAGE_NOTIFY_START_OF_STREAM, 0);
            Ok(v)
        }
    }

    /// Feeds Annex-B data (one or more NAL units with start codes) and shows any decoded frames.
    pub fn decode(&mut self, annexb: &[u8]) -> R<()> {
        unsafe {
            let buf = MFCreateMemoryBuffer(annexb.len() as u32).map_err(e("buffer"))?;
            let mut p = std::ptr::null_mut();
            buf.Lock(&mut p, None, None).map_err(e("buffer"))?;
            std::ptr::copy_nonoverlapping(annexb.as_ptr(), p, annexb.len());
            buf.Unlock().map_err(e("buffer"))?;
            buf.SetCurrentLength(annexb.len() as u32)
                .map_err(e("buffer"))?;
            let s = MFCreateSample().map_err(e("sample"))?;
            s.AddBuffer(&buf).map_err(e("sample"))?;
            let _ = s.SetSampleTime(self.ts);
            self.ts += 333_333;
            if let Err(err) = self.dec.ProcessInput(0, &s, 0) {
                if err.code() != MF_E_NOTACCEPTING {
                    return Err(format!("decode: {}", err.message()));
                }
                self.drain()?;
                let _ = self.dec.ProcessInput(0, &s, 0); // still busy: drop this piece
            }
        }
        self.drain()
    }

    fn drain(&mut self) -> R<()> {
        loop {
            let mut out = [MFT_OUTPUT_DATA_BUFFER {
                dwStreamID: 0,
                pSample: ManuallyDrop::new(None),
                dwStatus: 0,
                pEvents: ManuallyDrop::new(None),
            }];
            let mut status = 0u32;
            let r = unsafe { self.dec.ProcessOutput(0, &mut out, &mut status) };
            let sample = unsafe { ManuallyDrop::take(&mut out[0].pSample) };
            drop(unsafe { ManuallyDrop::take(&mut out[0].pEvents) });
            match r {
                Ok(()) => {
                    if let Some(s) = sample {
                        self.render(&s)?;
                    }
                }
                Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => return Ok(()),
                Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                    (self.frame, self.crop) = set_output_type(&self.dec)?;
                    self.vp = None;
                    self.in_views.clear();
                }
                Err(err) => return Err(format!("decode: {}", err.message())),
            }
        }
    }

    fn render(&mut self, sample: &IMFSample) -> R<()> {
        unsafe {
            let mut rc = RECT::default();
            let _ = GetClientRect(self.hwnd, &mut rc);
            let (cw, ch) = (rc.right.max(0) as u32, rc.bottom.max(0) as u32);
            if cw == 0 || ch == 0 {
                return Ok(()); // minimized
            }
            if (cw, ch) != self.client {
                self.out_view = None;
                self.swap
                    .ResizeBuffers(0, cw, ch, DXGI_FORMAT_UNKNOWN, DXGI_SWAP_CHAIN_FLAG(0))
                    .map_err(e("resize"))?;
                self.client = (cw, ch);
            }

            let dx: IMFDXGIBuffer = sample
                .GetBufferByIndex(0)
                .and_then(|b| b.cast())
                .map_err(e("frame is not on the GPU"))?;
            let mut tex: Option<ID3D11Texture2D> = None;
            dx.GetResource(&ID3D11Texture2D::IID, &mut tex as *mut _ as *mut _)
                .map_err(e("frame"))?;
            let tex = tex.ok_or("frame")?;
            let slice = dx.GetSubresourceIndex().map_err(e("frame"))?;

            if self.vp.is_none() {
                let desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                    InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                    InputFrameRate: DXGI_RATIONAL {
                        Numerator: 30,
                        Denominator: 1,
                    },
                    InputWidth: self.frame.0,
                    InputHeight: self.frame.1,
                    OutputFrameRate: DXGI_RATIONAL {
                        Numerator: 30,
                        Denominator: 1,
                    },
                    OutputWidth: cw,
                    OutputHeight: ch,
                    Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                };
                let en = self
                    .vdev
                    .CreateVideoProcessorEnumerator(&desc)
                    .map_err(e("video processor"))?;
                let vp = self
                    .vdev
                    .CreateVideoProcessor(&en, 0)
                    .map_err(e("video processor"))?;
                self.vctx
                    .VideoProcessorSetStreamAutoProcessingMode(&vp, 0, false);
                self.vctx.VideoProcessorSetStreamFrameFormat(
                    &vp,
                    0,
                    D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                );
                let black = D3D11_VIDEO_COLOR {
                    Anonymous: D3D11_VIDEO_COLOR_0 {
                        RGBA: D3D11_VIDEO_COLOR_RGBA {
                            R: 0.0,
                            G: 0.0,
                            B: 0.0,
                            A: 1.0,
                        },
                    },
                };
                self.vctx
                    .VideoProcessorSetOutputBackgroundColor(&vp, false, &black);
                self.vp = Some((en, vp));
                self.out_view = None;
            }
            let (en, vp) = self.vp.as_ref().unwrap();

            let key = tex.as_raw() as usize;
            let view = match self
                .in_views
                .iter()
                .find(|(k, s, _)| *k == key && *s == slice)
            {
                Some((_, _, v)) => v.clone(),
                None => {
                    let d = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                        FourCC: 0,
                        ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                        Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                            Texture2D: D3D11_TEX2D_VPIV {
                                MipSlice: 0,
                                ArraySlice: slice,
                            },
                        },
                    };
                    let mut v = None;
                    self.vdev
                        .CreateVideoProcessorInputView(&tex, en, &d, Some(&mut v))
                        .map_err(e("input view"))?;
                    let v = v.unwrap();
                    if self.in_views.len() > 64 {
                        self.in_views.clear();
                    }
                    self.in_views.push((key, slice, v.clone()));
                    v
                }
            };

            if self.out_view.is_none() {
                let back: ID3D11Texture2D = self.swap.GetBuffer(0).map_err(e("back buffer"))?;
                let d = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                    ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                    Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                        Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                    },
                };
                let mut v = None;
                self.vdev
                    .CreateVideoProcessorOutputView(&back, en, &d, Some(&mut v))
                    .map_err(e("output view"))?;
                self.out_view = v;
            }

            // letterbox: fit the picture into the window keeping its aspect ratio
            let (sw, sh) = (
                (self.crop.right - self.crop.left) as f32,
                (self.crop.bottom - self.crop.top) as f32,
            );
            let scale = (cw as f32 / sw).min(ch as f32 / sh);
            let (dw, dh) = ((sw * scale) as i32, (sh * scale) as i32);
            let dst = RECT {
                left: (cw as i32 - dw) / 2,
                top: (ch as i32 - dh) / 2,
                right: (cw as i32 - dw) / 2 + dw,
                bottom: (ch as i32 - dh) / 2 + dh,
            };
            let target = RECT {
                left: 0,
                top: 0,
                right: cw as i32,
                bottom: ch as i32,
            };
            self.vctx
                .VideoProcessorSetStreamSourceRect(vp, 0, true, Some(&self.crop));
            self.vctx
                .VideoProcessorSetStreamDestRect(vp, 0, true, Some(&dst));
            self.vctx
                .VideoProcessorSetOutputTargetRect(vp, true, Some(&target));

            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: true.into(),
                pInputSurface: ManuallyDrop::new(Some(view)),
                ..Default::default()
            }];
            let r = self
                .vctx
                .VideoProcessorBlt(vp, self.out_view.as_ref().unwrap(), 0, &streams);
            ManuallyDrop::drop(&mut streams[0].pInputSurface);
            r.map_err(e("draw"))?;
            // 0 = don't wait for vsync: after a stall, queued frames catch up at once
            self.swap
                .Present(0, DXGI_PRESENT(0))
                .ok()
                .map_err(e("present"))?;
            self.frames += 1;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    #[test]
    fn cascade_spot_moves_off_taken_corners() {
        let rc = RECT {
            left: 100,
            top: 50,
            right: 300,
            bottom: 200,
        };
        assert_eq!(cascade_spot(rc, &[]), rc);
        let moved = cascade_spot(rc, &[rc]);
        assert_eq!((moved.left, moved.top), (132, 82));
        assert_eq!(
            (moved.right - moved.left, moved.bottom - moved.top),
            (rc.right - rc.left, rc.bottom - rc.top)
        );
        let stacked = cascade_spot(rc, &[rc, moved]);
        assert_eq!((stacked.left, stacked.top), (164, 114));
    }

    #[test]
    fn hevc_decoder_survives_setup_and_decodes() {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            mf_startup();
            let Some(dec) = find_decoder(true) else {
                eprintln!("skip: no HEVC decoder installed (HEVC Video Extensions)");
                return;
            };
            let attrs = dec.GetAttributes().unwrap();
            attrs.SetUINT32(&CODECAPI_AVLowLatencyMode, 1).unwrap();
            let (mut frame, mut crop) = set_types(&dec, true).unwrap();
            dec.GetOutputStreamInfo(0).unwrap();

            let mut ts = 0i64;
            let mut decoded = 0u32;
            for nal in crate::depack::annex_b_units(include_bytes!("../testdata/320x240.h265")) {
                let buf = MFCreateMemoryBuffer(nal.len() as u32).unwrap();
                let mut p = std::ptr::null_mut();
                buf.Lock(&mut p, None, None).unwrap();
                std::ptr::copy_nonoverlapping(nal.as_ptr(), p, nal.len());
                buf.Unlock().unwrap();
                buf.SetCurrentLength(nal.len() as u32).unwrap();
                let s = MFCreateSample().unwrap();
                s.AddBuffer(&buf).unwrap();
                ts += 33_333;
                s.SetSampleTime(ts).unwrap();
                dec.ProcessInput(0, &s, 0).unwrap();

                loop {
                    let info = dec.GetOutputStreamInfo(0).unwrap();
                    let sample = MFCreateSample().unwrap();
                    sample
                        .AddBuffer(&MFCreateMemoryBuffer(info.cbSize.max(1)).unwrap())
                        .unwrap();
                    let mut out = [MFT_OUTPUT_DATA_BUFFER {
                        dwStreamID: 0,
                        pSample: ManuallyDrop::new(Some(sample)),
                        dwStatus: 0,
                        pEvents: ManuallyDrop::new(None),
                    }];
                    let mut status = 0u32;
                    let r = dec.ProcessOutput(0, &mut out, &mut status);
                    drop(ManuallyDrop::take(&mut out[0].pSample));
                    drop(ManuallyDrop::take(&mut out[0].pEvents));
                    match r {
                        Ok(()) => decoded += 1,
                        Err(err) if err.code() == MF_E_TRANSFORM_NEED_MORE_INPUT => break,
                        Err(err) if err.code() == MF_E_TRANSFORM_STREAM_CHANGE => {
                            (frame, crop) = set_output_type(&dec).unwrap();
                        }
                        Err(err) => panic!("ProcessOutput: {}", err.message()),
                    }
                }
            }
            assert!(decoded > 0, "no frame decoded");
            assert!(frame.0 >= 320 && frame.1 >= 240);
            assert_eq!((crop.right - crop.left, crop.bottom - crop.top), (320, 240));
        }
    }
}
