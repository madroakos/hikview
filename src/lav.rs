//! DirectShow playback through the installed 64-bit LAV Video Decoder.

use crate::{depack, hevc};
use std::ffi::c_void;
use std::mem::ManuallyDrop;
use std::ptr::{copy_nonoverlapping, null, null_mut};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicPtr, Ordering::Relaxed};
use windows::Win32::Foundation::{E_NOTIMPL, E_OUTOFMEMORY, E_POINTER, HWND, RECT, S_FALSE, S_OK};
use windows::Win32::Media::DirectShow::*;
use windows::Win32::Media::IReferenceClock;
use windows::Win32::Media::MediaFoundation::{
    AM_MEDIA_TYPE, CLSID_FilterGraph, CLSID_VideoMixingRenderer9, FORMAT_VideoInfo2,
    MFMediaType_Video, MFVideoFormat_HEVC, VIDEOINFOHEADER2,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, CoCreateInstance, CoTaskMemAlloc, IPersist_Impl,
};
use windows::Win32::UI::WindowsAndMessaging::GetClientRect;
use windows::core::{
    GUID, HRESULT, IUnknownImpl, Interface, OutRef, PCWSTR, PWSTR, Ref, implement, w,
};

const LAV_VIDEO_DECODER: GUID = GUID::from_u128(0xee30215d_164f_4a92_a4eb_9d4c13390f9f);
const ANNEX_B_SOURCE: GUID = GUID::from_u128(0x43f25b88_98ae_4f83_9574_15a745d491eb);
const OUTPUT_PIN_ID: PCWSTR = w!("Output");

// DirectShow calls pins on streaming threads. Both this source and LAV's
// in-process input pin support concurrent calls in the graph's MTA.
#[derive(Clone)]
struct GraphPin(IPin);

unsafe impl Send for GraphPin {}
unsafe impl Sync for GraphPin {}

// A one-pin push source. The camera thread writes samples directly to the
// allocator and decoder input after the graph has connected both filters.
#[derive(Default)]
#[implement(IBaseFilter, IPin)]
struct AnnexBSource {
    peer: Mutex<Option<GraphPin>>,
    state: AtomicI32,
    // Not counted: the graph owns its filters, and clears this before it goes away.
    graph: AtomicPtr<c_void>,
}

impl IPersist_Impl for AnnexBSource_Impl {
    fn GetClassID(&self) -> windows::core::Result<GUID> {
        Ok(ANNEX_B_SOURCE)
    }
}

impl IMediaFilter_Impl for AnnexBSource_Impl {
    fn Stop(&self) -> windows::core::Result<()> {
        self.state.store(State_Stopped.0, Relaxed);
        Ok(())
    }

    fn Pause(&self) -> windows::core::Result<()> {
        self.state.store(State_Paused.0, Relaxed);
        Ok(())
    }

    fn Run(&self, _: i64) -> windows::core::Result<()> {
        self.state.store(State_Running.0, Relaxed);
        Ok(())
    }

    fn GetState(&self, _: u32) -> windows::core::Result<FILTER_STATE> {
        Ok(FILTER_STATE(self.state.load(Relaxed)))
    }

    fn SetSyncSource(&self, _: Ref<IReferenceClock>) -> windows::core::Result<()> {
        Ok(())
    }

    fn GetSyncSource(&self) -> windows::core::Result<IReferenceClock> {
        Err(E_NOTIMPL.into())
    }
}

impl IBaseFilter_Impl for AnnexBSource_Impl {
    fn EnumPins(&self) -> windows::core::Result<IEnumPins> {
        Ok(SourcePins {
            pin: GraphPin(self.to_interface()),
            consumed: AtomicBool::new(false),
        }
        .into())
    }

    fn FindPin(&self, id: &PCWSTR) -> windows::core::Result<IPin> {
        if !id.is_null() && unsafe { id.as_wide() == OUTPUT_PIN_ID.as_wide() } {
            Ok(self.to_interface())
        } else {
            Err(VFW_E_NOT_FOUND.into())
        }
    }

    fn QueryFilterInfo(&self, info: *mut FILTER_INFO) -> windows::core::Result<()> {
        let info = unsafe { info.as_mut() }.ok_or(E_POINTER)?;
        let graph = self.graph.load(Relaxed);
        // Windows refuses to connect pins whose filter does not name its graph.
        let graph = unsafe { IFilterGraph::from_raw_borrowed(&graph) }.cloned();
        *info = FILTER_INFO {
            pGraph: ManuallyDrop::new(graph),
            ..Default::default()
        };
        let filter_name = w!("HikView Annex-B Source");
        let name = unsafe { filter_name.as_wide() };
        info.achName[..name.len()].copy_from_slice(name);
        Ok(())
    }

    fn JoinFilterGraph(&self, graph: Ref<IFilterGraph>, _: &PCWSTR) -> windows::core::Result<()> {
        let graph = graph.as_ref().map_or(null_mut(), |g| g.as_raw());
        self.graph.store(graph, Relaxed);
        Ok(())
    }

    fn QueryVendorInfo(&self) -> windows::core::Result<PWSTR> {
        Err(E_NOTIMPL.into())
    }
}

#[implement(IEnumPins)]
struct SourcePins {
    pin: GraphPin,
    consumed: AtomicBool,
}

impl IEnumPins_Impl for SourcePins_Impl {
    fn Next(&self, count: u32, pins: *mut Option<IPin>, fetched: *mut u32) -> HRESULT {
        if pins.is_null() || (fetched.is_null() && count != 1) {
            return E_POINTER;
        }
        let next = count != 0 && !self.consumed.swap(true, Relaxed);
        unsafe {
            if next {
                pins.write(Some(self.pin.0.clone()));
            }
            if !fetched.is_null() {
                fetched.write(u32::from(next));
            }
        }
        if u32::from(next) == count {
            S_OK
        } else {
            S_FALSE
        }
    }

    fn Skip(&self, count: u32) -> windows::core::Result<()> {
        if count == 0 || (!self.consumed.swap(true, Relaxed) && count == 1) {
            Ok(())
        } else {
            Err(S_FALSE.into())
        }
    }

    fn Reset(&self) -> windows::core::Result<()> {
        self.consumed.store(false, Relaxed);
        Ok(())
    }

    fn Clone(&self) -> windows::core::Result<IEnumPins> {
        Ok(SourcePins {
            pin: self.pin.clone(),
            consumed: AtomicBool::new(self.consumed.load(Relaxed)),
        }
        .into())
    }
}

impl IPin_Impl for AnnexBSource_Impl {
    fn QueryDirection(&self) -> windows::core::Result<PIN_DIRECTION> {
        Ok(PINDIR_OUTPUT)
    }

    fn Connect(
        &self,
        peer: Ref<IPin>,
        media_type: *const AM_MEDIA_TYPE,
    ) -> windows::core::Result<()> {
        let peer = peer.ok()?;
        if media_type.is_null() {
            return Err(E_POINTER.into());
        }
        if self.ConnectedTo().is_ok() {
            return Err(VFW_E_ALREADY_CONNECTED.into());
        }
        unsafe { peer.ReceiveConnection(&self.to_interface::<IPin>(), media_type)? };
        *self.peer.lock().unwrap() = Some(GraphPin(peer.clone()));
        Ok(())
    }

    fn ReceiveConnection(
        &self,
        _: Ref<IPin>,
        _: *const AM_MEDIA_TYPE,
    ) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn Disconnect(&self) -> windows::core::Result<()> {
        self.peer.lock().unwrap().take();
        Ok(())
    }

    fn ConnectedTo(&self) -> windows::core::Result<IPin> {
        self.peer
            .lock()
            .unwrap()
            .as_ref()
            .map(|peer| peer.0.clone())
            .ok_or(VFW_E_NOT_CONNECTED.into())
    }

    fn ConnectionMediaType(&self, media_type: *mut AM_MEDIA_TYPE) -> windows::core::Result<()> {
        unsafe { self.ConnectedTo()?.ConnectionMediaType(media_type) }
    }

    fn QueryPinInfo(&self, info: *mut PIN_INFO) -> windows::core::Result<()> {
        let info = unsafe { info.as_mut() }.ok_or(E_POINTER)?;
        *info = PIN_INFO {
            pFilter: ManuallyDrop::new(Some(self.to_interface())),
            dir: PINDIR_OUTPUT,
            ..Default::default()
        };
        let name = unsafe { OUTPUT_PIN_ID.as_wide() };
        info.achName[..name.len()].copy_from_slice(name);
        Ok(())
    }

    fn QueryId(&self) -> windows::core::Result<PWSTR> {
        unsafe {
            let len = OUTPUT_PIN_ID.as_wide().len() + 1;
            let id = CoTaskMemAlloc(len * size_of::<u16>()).cast::<u16>();
            if id.is_null() {
                return Err(E_OUTOFMEMORY.into());
            }
            copy_nonoverlapping(OUTPUT_PIN_ID.as_ptr(), id, len);
            Ok(PWSTR(id))
        }
    }

    fn QueryAccept(&self, _: *const AM_MEDIA_TYPE) -> HRESULT {
        S_FALSE
    }

    fn EnumMediaTypes(&self) -> windows::core::Result<IEnumMediaTypes> {
        Err(E_NOTIMPL.into())
    }

    fn QueryInternalConnections(&self, _: OutRef<IPin>, _: *mut u32) -> windows::core::Result<()> {
        Err(E_NOTIMPL.into())
    }

    fn EndOfStream(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn BeginFlush(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn EndFlush(&self) -> windows::core::Result<()> {
        Ok(())
    }

    fn NewSegment(&self, _: i64, _: i64, _: f64) -> windows::core::Result<()> {
        Ok(())
    }
}

fn find_pin(filter: &IBaseFilter, direction: PIN_DIRECTION) -> windows::core::Result<IPin> {
    unsafe {
        let pins = filter.EnumPins()?;
        let mut item = [None];
        while pins.Next(&mut item, None) == S_OK {
            if let Some(pin) = item[0].take() {
                if pin.QueryDirection()? == direction {
                    return Ok(pin);
                }
            }
        }
    }
    Err(VFW_E_NOT_FOUND.into())
}

pub struct LavVideo {
    hwnd: HWND,
    decoder: Option<IBaseFilter>,
    playback: Option<LavGraph>,
    vps: Vec<u8>,
    pps: Vec<u8>,
}

impl LavVideo {
    pub fn new(hwnd: HWND) -> windows::core::Result<Self> {
        Ok(Self {
            hwnd,
            decoder: Some(Self::create_decoder()?),
            playback: None,
            vps: Vec::new(),
            pps: Vec::new(),
        })
    }

    fn create_decoder() -> windows::core::Result<IBaseFilter> {
        unsafe { CoCreateInstance(&LAV_VIDEO_DECODER, None, CLSCTX_INPROC_SERVER) }
    }

    pub fn decode(&mut self, annexb: &[u8]) -> Result<(), String> {
        for nal in depack::annex_b_units(annexb) {
            let payload = nal
                .strip_prefix(&[0, 0, 0, 1])
                .or_else(|| nal.strip_prefix(&[0, 0, 1]))
                .unwrap_or_default();
            let [header, _, sps_payload @ ..] = payload else {
                continue;
            };
            match (header >> 1) & 0x3f {
                32 => {
                    self.vps.clear();
                    self.vps.extend_from_slice(nal);
                }
                33 => {
                    if let Some(size) = hevc::dimensions(sps_payload) {
                        if self
                            .playback
                            .as_ref()
                            .is_none_or(|graph| graph.size != size)
                        {
                            // Wine's VMR9 cannot reconnect an input pin while running.
                            // Start it at the SPS size and rebuild on a resolution change.
                            self.playback = None;
                            let decoder = match self.decoder.take() {
                                Some(decoder) => decoder,
                                None => Self::create_decoder().map_err(|e| e.to_string())?,
                            };
                            let mut graph =
                                LavGraph::new(self.hwnd, &decoder, size).map_err(|e| {
                                    format!("LAV renderer setup for {}x{}: {e}", size.0, size.1)
                                })?;
                            if !self.vps.is_empty() {
                                graph.decode(&self.vps)?;
                            }
                            graph.decode(nal)?;
                            if !self.pps.is_empty() {
                                graph.decode(&self.pps)?;
                            }
                            self.playback = Some(graph);
                            continue;
                        }
                    }
                }
                34 => {
                    self.pps.clear();
                    self.pps.extend_from_slice(nal);
                }
                _ => {}
            }
            if let Some(graph) = &mut self.playback {
                graph.decode(nal)?;
            }
        }
        Ok(())
    }

    pub fn resize(&mut self, hwnd: HWND) {
        if let Some(graph) = &mut self.playback {
            graph.resize(hwnd);
        }
    }

    pub fn finish(&self) -> Result<(), String> {
        let graph = self
            .playback
            .as_ref()
            .ok_or("no valid HEVC sequence header")?;
        unsafe { graph.input.EndOfStream().map_err(|e| e.to_string()) }
    }

    pub fn reset_stream(&mut self) {
        self.playback = None;
        self.vps.clear();
        self.pps.clear();
    }
}

struct LavGraph {
    graph: IGraphBuilder,
    control: IMediaControl,
    source: IPin,
    input: IPin,
    receiver: IMemInputPin,
    allocator: IMemAllocator,
    renderer: IVMRWindowlessControl9,
    client: RECT,
    size: (i32, i32),
    capacity: i32,
}

impl LavGraph {
    fn new(hwnd: HWND, decoder: &IBaseFilter, size: (i32, i32)) -> windows::core::Result<Self> {
        unsafe {
            let graph: IGraphBuilder =
                CoCreateInstance(&CLSID_FilterGraph, None, CLSCTX_INPROC_SERVER)?;
            let render_filter: IBaseFilter =
                CoCreateInstance(&CLSID_VideoMixingRenderer9, None, CLSCTX_INPROC_SERVER)?;
            let config: IVMRFilterConfig9 = render_filter.cast()?;
            config.SetRenderingMode(VMR9Mode_Windowless.0 as u32)?;
            let renderer: IVMRWindowlessControl9 = render_filter.cast()?;
            renderer.SetVideoClippingWindow(hwnd)?;
            renderer.SetAspectRatioMode(VMR9ARMode_LetterBox.0 as u32)?;
            let source_filter: IBaseFilter = AnnexBSource::default().into();
            graph.AddFilter(&source_filter, w!("HikView Annex-B Source"))?;
            graph.AddFilter(decoder, w!("LAV Video Decoder"))?;
            graph.AddFilter(&render_filter, w!("Video Renderer"))?;

            let input = find_pin(decoder, PINDIR_INPUT)?;
            let source: IPin = source_filter.cast()?;
            let mut format = VIDEOINFOHEADER2::default();
            format.AvgTimePerFrame = 333_333;
            format.bmiHeader.biSize = size_of_val(&format.bmiHeader) as u32;
            format.bmiHeader.biWidth = size.0;
            format.bmiHeader.biHeight = size.1;
            format.bmiHeader.biCompression = MFVideoFormat_HEVC.data1;
            let media_type = AM_MEDIA_TYPE {
                majortype: MFMediaType_Video,
                subtype: MFVideoFormat_HEVC,
                bTemporalCompression: true.into(),
                formattype: FORMAT_VideoInfo2,
                cbFormat: size_of_val(&format) as u32,
                pbFormat: (&mut format as *mut VIDEOINFOHEADER2).cast(),
                ..Default::default()
            };
            graph.ConnectDirect(&source, &input, Some(&media_type))?;
            graph.ConnectDirect(
                &find_pin(decoder, PINDIR_OUTPUT)?,
                &find_pin(&render_filter, PINDIR_INPUT)?,
                None,
            )?;

            let receiver: IMemInputPin = input.cast()?;
            let allocator = receiver.GetAllocator()?;
            let control: IMediaControl = graph.cast()?;
            let filter: IMediaFilter = graph.cast()?;
            filter.SetSyncSource(None::<&IReferenceClock>)?;
            let mut video = Self {
                graph,
                control,
                source,
                input,
                receiver,
                allocator,
                renderer,
                client: RECT::default(),
                size,
                capacity: 0,
            };
            video.allocate(256 * 1024)?;
            video.resize(hwnd);
            video.control.Run()?;
            video.input.NewSegment(0, i64::MAX, 1.0)?;
            Ok(video)
        }
    }

    unsafe fn allocate(&mut self, size: i32) -> windows::core::Result<()> {
        unsafe {
            self.allocator.Decommit()?;
            let props = self.allocator.SetProperties(&ALLOCATOR_PROPERTIES {
                cBuffers: 1,
                cbBuffer: size,
                cbAlign: 1,
                cbPrefix: 0,
            })?;
            self.receiver.NotifyAllocator(&self.allocator, false)?;
            self.allocator.Commit()?;
            self.capacity = props.cbBuffer;
            Ok(())
        }
    }

    fn decode(&mut self, annexb: &[u8]) -> Result<(), String> {
        let len = i32::try_from(annexb.len()).map_err(|_| "HEVC sample is too large")?;
        unsafe {
            if len > self.capacity {
                self.allocate(len).map_err(|e| e.to_string())?;
            }
            let mut sample = None;
            self.allocator
                .GetBuffer(&mut sample, None, None, 0)
                .map_err(|e| e.to_string())?;
            let sample = sample.ok_or("LAV sample unavailable")?;
            if len > sample.GetSize() {
                return Err("LAV sample buffer is too small".into());
            }
            let buf = sample.GetPointer().map_err(|e| e.to_string())?;
            copy_nonoverlapping(annexb.as_ptr(), buf, annexb.len());
            sample.SetActualDataLength(len).map_err(|e| e.to_string())?;
            self.receiver.Receive(&sample).map_err(|e| e.to_string())
        }
    }

    fn resize(&mut self, hwnd: HWND) {
        unsafe {
            let mut client = RECT::default();
            if GetClientRect(hwnd, &mut client).is_ok()
                && client != self.client
                && client.right > 0
                && client.bottom > 0
                && self.renderer.SetVideoPosition(null(), &client).is_ok()
            {
                self.client = client;
            }
        }
    }
}

impl Drop for LavGraph {
    fn drop(&mut self) {
        unsafe {
            let _ = self.control.Stop();
            let _ = self.allocator.Decommit();
            let _ = self.graph.Disconnect(&self.input);
            let _ = self.graph.Disconnect(&self.source);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx};

    fn graph_of(filter: &IBaseFilter) -> Option<IFilterGraph> {
        let mut info = FILTER_INFO::default();
        unsafe { filter.QueryFilterInfo(&mut info).unwrap() };
        ManuallyDrop::into_inner(info.pGraph)
    }

    #[test]
    fn source_names_the_graph_it_is_in() {
        unsafe {
            let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
            let graph: IGraphBuilder =
                CoCreateInstance(&CLSID_FilterGraph, None, CLSCTX_INPROC_SERVER).unwrap();
            let source: IBaseFilter = AnnexBSource::default().into();
            assert!(graph_of(&source).is_none());
            graph.AddFilter(&source, w!("source")).unwrap();
            assert_eq!(graph_of(&source), Some(graph.cast().unwrap()));
            graph.RemoveFilter(&source).unwrap();
            assert!(graph_of(&source).is_none());
        }
    }
}
