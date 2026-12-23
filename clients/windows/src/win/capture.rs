//! Windows.Graphics.Capture. Full screen (the default): one capture item for
//! the chosen monitor. Private mode (opt-in): one item per top-level window of
//! the bound app instance, composited on black; no window means no frame,
//! and a failed window capture means no frame (never a fallback to the
//! monitor). D3D11 staging readback, then JPEG through WIC.
//!
//! Capture sessions stay open between frames, so Windows keeps its yellow
//! capture border around what is being shared for the whole run: the
//! system's own live indicator, next to the client's disclosure line.

use std::cell::RefCell;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use freefall_client_core::backend::{Capture, Frame};
use freefall_client_core::privacy::{CapturePlan, TargetBinding, WindowInfo};
use freefall_client_core::protocol::DisplayInfo;
use windows::Foundation::TypedEventHandler;
use windows::Graphics::Capture::{
    Direct3D11CaptureFrame, Direct3D11CaptureFramePool, GraphicsCaptureItem, GraphicsCaptureSession,
    IDirect3D11CaptureFramePoolStatics2, IGraphicsCaptureSessionStatics,
};
use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
use windows::Graphics::DirectX::DirectXPixelFormat;
use windows::Graphics::SizeInt32;
use windows::Win32::Foundation::{E_ACCESSDENIED, HMODULE, LPARAM, POINT, RECT, S_OK};
use windows::Win32::Graphics::Direct3D::{D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_UNKNOWN, D3D_DRIVER_TYPE_WARP};
use windows::Win32::Graphics::Direct3D11::{
    D3D11_BIND_RENDER_TARGET, D3D11_CPU_ACCESS_READ, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_MAP_READ,
    D3D11_MAPPED_SUBRESOURCE, D3D11_SDK_VERSION, D3D11_TEX2D_VPIV, D3D11_TEX2D_VPOV, D3D11_TEXTURE2D_DESC,
    D3D11_USAGE_DEFAULT, D3D11_USAGE_STAGING, D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE, D3D11_VIDEO_PROCESSOR_CONTENT_DESC,
    D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0,
    D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC, D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0, D3D11_VIDEO_PROCESSOR_STREAM,
    D3D11_VIDEO_USAGE_PLAYBACK_NORMAL, D3D11_VPIV_DIMENSION_TEXTURE2D, D3D11_VPOV_DIMENSION_TEXTURE2D,
    D3D11CreateDevice, ID3D11Device, ID3D11DeviceContext, ID3D11Multithread, ID3D11Texture2D, ID3D11VideoContext,
    ID3D11VideoDevice, ID3D11VideoProcessor, ID3D11VideoProcessorEnumerator, ID3D11VideoProcessorOutputView,
};
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_MODE_ROTATION_ROTATE90, DXGI_MODE_ROTATION_ROTATE180,
    DXGI_MODE_ROTATION_ROTATE270, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    CreateDXGIFactory1, DXGI_ERROR_ACCESS_LOST, DXGI_ERROR_NOT_FOUND, DXGI_ERROR_WAIT_TIMEOUT, DXGI_OUTDUPL_FRAME_INFO,
    IDXGIAdapter, IDXGIDevice, IDXGIFactory1, IDXGIOutput1, IDXGIOutputDuplication, IDXGIResource,
};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BitBlt, CAPTUREBLT, CreateCompatibleBitmap, CreateCompatibleDC,
    DIB_RGB_COLORS, DeleteDC, DeleteObject, EnumDisplayMonitors, GetDC, GetDIBits, GetMonitorInfoW, HBITMAP, HDC,
    HGDIOBJ, HMONITOR, MONITORINFO, ReleaseDC, SRCCOPY, SelectObject,
};
use windows::Win32::System::LibraryLoader::{LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW};
use windows::Win32::System::RemoteDesktop::ProcessIdToSessionId;
use windows::Win32::System::Threading::GetCurrentProcessId;
use windows::Win32::System::WinRT::Direct3D11::{CreateDirect3D11DeviceFromDXGIDevice, IDirect3DDxgiInterfaceAccess};
use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
use windows::Win32::UI::WindowsAndMessaging::{GetCursorPos, MONITORINFOF_PRIMARY};
use windows::core::{BOOL, IInspectable, Interface, w};

use super::jpeg::Jpeg;
use super::probe;
use crate::display;
use crate::frame::{self, Bgra, CaptureBackend, CaptureMode, Layer};
use crate::reuse::FrameCache;
use crate::staging::StagingKey;
use crate::winlist;

const FORMAT: DirectXPixelFormat = DirectXPixelFormat::B8G8R8A8UIntNormalized;
const FIRST_FRAME_WAIT: Duration = Duration::from_secs(2);

fn err(what: &'static str) -> impl Fn(windows::core::Error) -> String {
    move |e| format!("capture: {what}: {e}")
}

// WinRT capture statics are activated fresh via `windows::core::factory` on
// every call instead of the generated static methods (`IsSupported`,
// `CreateFreeThreaded`): in `windows` 0.62.2 those go through a process-wide
// `FactoryCache` that caches non-agile factories across apartments/threads and
// faults with `c0000005` when a second thread opens capture (Windows 11 26200,
// PR #1512).
//
// Windows also unloads `GraphicsCapture.dll` when the last capture reference
// drops while its internal worker thread still runs, faulting at
// `<Unloaded_GraphicsCapture.dll>` on a subsequent session (PR #1512). Pin it
// once from System32 (`LOAD_LIBRARY_SEARCH_SYSTEM32`) and never free the handle.
fn pin_capture_dll() -> Result<(), String> {
    static PINNED: OnceLock<Result<(), String>> = OnceLock::new();
    PINNED
        .get_or_init(|| {
            // SAFETY: NUL-terminated static UTF-16 DLL name resolved strictly from System32.
            let _module = unsafe { LoadLibraryExW(w!("GraphicsCapture.dll"), None, LOAD_LIBRARY_SEARCH_SYSTEM32) }
                .map_err(|e| format!("GraphicsCapture.dll: {} ({:#010x})", e.message(), e.code().0))?;
            // Intentionally leaked: `HMODULE` has no Drop, keeping the DLL pinned for process lifetime.
            Ok(())
        })
        .clone()
}

fn support_error(e: windows::core::Error) -> String {
    let mut message = format!("{} ({:#010x})", e.message(), e.code().0);
    if e.code() == E_ACCESSDENIED {
        message.push_str(
            ". Windows denied the support check. Run from a signed-in desktop session; a successful --fake run \
             does not test capture access. Use --check-capture to retry without sharing a frame",
        );
    }
    message
}

/// Check `GraphicsCaptureSession::IsSupported()` without touching `windows-rs`'s
/// process-wide `FactoryCache`, preserving the exact WinRT error + hex HRESULT.
/// Safe to call from both STA (UI thread) and MTA (worker threads).
pub fn is_supported() -> Result<bool, String> {
    pin_capture_dll()?;
    let statics: IGraphicsCaptureSessionStatics =
        windows::core::factory::<GraphicsCaptureSession, IGraphicsCaptureSessionStatics>().map_err(support_error)?;
    let mut supported = false;
    // SAFETY: valid statics interface pointer and out pointer to a local bool.
    unsafe { (Interface::vtable(&statics).IsSupported)(Interface::as_raw(&statics), &mut supported) }
        .ok()
        .map_err(support_error)?;
    Ok(supported)
}

/// The same local probe for a real run and `--check-capture` (#1790). No
/// capture item, graphics device or stream is created here.
pub(crate) fn check_support() -> Result<(), String> {
    let mut session = 0u32;
    // SAFETY: a plain out-parameter call on this process's own id.
    let session = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }
        .ok()
        .map(|_| session);
    let consent = super::consent_status("graphicsCaptureProgrammatic");
    let supported = if frame::should_probe_wgc(CaptureMode::Wgc, session, consent.is_ok()) {
        is_supported()
    } else {
        Ok(false)
    };
    frame::select_capture_backend_with_consent(CaptureMode::Wgc, session, consent, supported, false).map(|_| ())
}

fn create_free_threaded(
    device: &IDirect3DDevice,
    format: DirectXPixelFormat,
    buffers: i32,
    size: SizeInt32,
) -> Result<Direct3D11CaptureFramePool, String> {
    let statics: IDirect3D11CaptureFramePoolStatics2 =
        windows::core::factory::<Direct3D11CaptureFramePool, IDirect3D11CaptureFramePoolStatics2>()
            .map_err(err("frame pool statics"))?;
    let mut pool: Option<Direct3D11CaptureFramePool> = None;
    // SAFETY: valid statics interface and device; callee writes one owned reference into `pool`.
    unsafe {
        (Interface::vtable(&statics).CreateFreeThreaded)(
            Interface::as_raw(&statics),
            Interface::as_raw(device),
            format,
            buffers,
            size,
            &mut pool as *mut _ as *mut _,
        )
    }
    .ok()
    .map_err(err("frame pool"))?;
    pool.ok_or_else(|| "capture: no frame pool".into())
}

/// Cached D3D11 hardware video processor downscaler for 2K/4K full-screen capture.
/// Downscales directly on the GPU before staging readback (slashing 4K PCIe copy
/// bandwidth by 4x and skipping CPU box filtering). Falls back transparently if
/// the driver or WARP lacks D3D11 video processor support.
struct GpuScaler {
    src_w: u32,
    src_h: u32,
    dst_w: u32,
    dst_h: u32,
    video_device: ID3D11VideoDevice,
    video_context: ID3D11VideoContext,
    enumerator: ID3D11VideoProcessorEnumerator,
    processor: ID3D11VideoProcessor,
    output_tex: ID3D11Texture2D,
    output_view: ID3D11VideoProcessorOutputView,
}

impl GpuScaler {
    fn new(
        device: &ID3D11Device,
        context: &ID3D11DeviceContext,
        src_w: u32,
        src_h: u32,
        dst_w: u32,
        dst_h: u32,
    ) -> Option<Self> {
        // SAFETY: standard D3D11 video processor creation on the capture device.
        unsafe {
            let video_device: ID3D11VideoDevice = device.cast().ok()?;
            let video_context: ID3D11VideoContext = context.cast().ok()?;
            let content_desc = D3D11_VIDEO_PROCESSOR_CONTENT_DESC {
                InputFrameFormat: D3D11_VIDEO_FRAME_FORMAT_PROGRESSIVE,
                InputWidth: src_w,
                InputHeight: src_h,
                OutputWidth: dst_w,
                OutputHeight: dst_h,
                Usage: D3D11_VIDEO_USAGE_PLAYBACK_NORMAL,
                ..Default::default()
            };
            let enumerator = video_device.CreateVideoProcessorEnumerator(&content_desc).ok()?;
            let processor = video_device.CreateVideoProcessor(&enumerator, 0).ok()?;
            let tex_desc = D3D11_TEXTURE2D_DESC {
                Width: dst_w,
                Height: dst_h,
                MipLevels: 1,
                ArraySize: 1,
                Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                Usage: D3D11_USAGE_DEFAULT,
                BindFlags: D3D11_BIND_RENDER_TARGET.0 as u32,
                CPUAccessFlags: 0,
                MiscFlags: 0,
            };
            let mut output_tex: Option<ID3D11Texture2D> = None;
            device.CreateTexture2D(&tex_desc, None, Some(&mut output_tex)).ok()?;
            let output_tex = output_tex?;
            let out_view_desc = D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC {
                ViewDimension: D3D11_VPOV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_OUTPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPOV { MipSlice: 0 },
                },
            };
            let mut output_view: Option<ID3D11VideoProcessorOutputView> = None;
            video_device
                .CreateVideoProcessorOutputView(&output_tex, &enumerator, &out_view_desc, Some(&mut output_view))
                .ok()?;
            let output_view = output_view?;
            Some(Self {
                src_w,
                src_h,
                dst_w,
                dst_h,
                video_device,
                video_context,
                enumerator,
                processor,
                output_tex,
                output_view,
            })
        }
    }

    fn matches(&self, src_w: u32, src_h: u32, dst_w: u32, dst_h: u32) -> bool {
        self.src_w == src_w && self.src_h == src_h && self.dst_w == dst_w && self.dst_h == dst_h
    }

    fn blit(&self, src: &ID3D11Texture2D, src_w: u32, src_h: u32) -> Option<&ID3D11Texture2D> {
        // SAFETY: `src` lives on the same D3D11 device; input view is dropped after Blt.
        unsafe {
            let in_view_desc = D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC {
                FourCC: 0,
                ViewDimension: D3D11_VPIV_DIMENSION_TEXTURE2D,
                Anonymous: D3D11_VIDEO_PROCESSOR_INPUT_VIEW_DESC_0 {
                    Texture2D: D3D11_TEX2D_VPIV {
                        MipSlice: 0,
                        ArraySlice: 0,
                    },
                },
            };
            let mut in_view = None;
            self.video_device
                .CreateVideoProcessorInputView(src, &self.enumerator, &in_view_desc, Some(&mut in_view))
                .ok()?;
            let in_view = in_view?;
            let src_rect = RECT {
                left: 0,
                top: 0,
                right: src_w as i32,
                bottom: src_h as i32,
            };
            let dst_rect = RECT {
                left: 0,
                top: 0,
                right: self.dst_w as i32,
                bottom: self.dst_h as i32,
            };
            self.video_context
                .VideoProcessorSetStreamSourceRect(&self.processor, 0, true, Some(&src_rect));
            self.video_context
                .VideoProcessorSetStreamDestRect(&self.processor, 0, true, Some(&dst_rect));
            self.video_context
                .VideoProcessorSetOutputTargetRect(&self.processor, true, Some(&dst_rect));
            let mut streams = [D3D11_VIDEO_PROCESSOR_STREAM {
                Enable: BOOL(1),
                pInputSurface: std::mem::ManuallyDrop::new(Some(in_view)),
                ..Default::default()
            }];
            let res = self
                .video_context
                .VideoProcessorBlt(&self.processor, &self.output_view, 0, &streams);
            // ManuallyDrop inside stream must be explicitly dropped after VideoProcessorBlt.
            std::mem::ManuallyDrop::drop(&mut streams[0].pInputSurface);
            res.ok()?;
            Some(&self.output_tex)
        }
    }
}

/// A stream's staging texture and the layout it was created for, reused
/// while the captured texture keeps that layout (`StagingKey::matches`).
struct StagingTexture {
    key: StagingKey,
    texture: ID3D11Texture2D,
}

struct D3d {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    winrt: Option<IDirect3DDevice>,
}

impl D3d {
    fn create(adapter: Option<&IDXGIAdapter>, with_winrt: bool) -> Result<D3d, String> {
        let mut device: Option<ID3D11Device> = None;
        let mut context: Option<ID3D11DeviceContext> = None;
        // SAFETY: out pointers are valid for the call.
        let created = unsafe {
            let driver = if adapter.is_some() {
                D3D_DRIVER_TYPE_UNKNOWN
            } else {
                D3D_DRIVER_TYPE_HARDWARE
            };
            D3D11CreateDevice(
                adapter,
                driver,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )
        };
        if let Err(hw_err) = created {
            if adapter.is_some() {
                return Err(err("D3D11 adapter device")(hw_err));
            }
            // Hardware D3D11 unavailable (VM/Basic Display Adapter): try WARP
            // software rasterizer so WGC still works with its yellow border.
            device = None;
            context = None;
            // SAFETY: out pointers are valid for the call.
            unsafe {
                D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    None,
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                )
            }
            .map_err(|warp_err| format!("capture: D3D11 device: hardware ({hw_err}); WARP ({warp_err})"))?;
        }
        let device = device.ok_or("capture: no D3D11 device")?;
        let context = context.ok_or("capture: no D3D11 context")?;
        // The frame pools are free-threaded: Windows uses this device from its
        // capture thread while ours copies and maps on the immediate context.
        // The immediate context is not thread-safe on its own.
        let guard: ID3D11Multithread = context.cast().map_err(err("D3D11 multithread"))?;
        // SAFETY: a valid context; the call only sets a flag.
        let _ = unsafe { guard.SetMultithreadProtected(true) };
        let winrt = if with_winrt {
            let dxgi: IDXGIDevice = device.cast().map_err(err("DXGI device"))?;
            // SAFETY: a valid DXGI device.
            let dev: IDirect3DDevice = unsafe { CreateDirect3D11DeviceFromDXGIDevice(&dxgi) }
                .and_then(|i| i.cast())
                .map_err(err("WinRT device"))?;
            Some(dev)
        } else {
            None
        };
        Ok(D3d { device, context, winrt })
    }

    fn new() -> Result<D3d, String> {
        Self::create(None, true)
    }

    fn winrt(&self) -> Result<&IDirect3DDevice, String> {
        self.winrt
            .as_ref()
            .ok_or_else(|| "capture: missing WinRT device".into())
    }

    /// Try GPU-accelerated D3D11 VideoProcessor downscale into `dst_w x dst_h` before
    /// staging readback. Returns `None` if unsupported so callers fall back cleanly to CPU.
    fn try_read_scaled(
        &self,
        texture: &ID3D11Texture2D,
        size: SizeInt32,
        dst: (u32, u32),
        scaler: &mut Option<GpuScaler>,
        staging: &mut Option<StagingTexture>,
    ) -> Option<Result<Bgra, String>> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid D3D11 texture query.
        unsafe { texture.GetDesc(&mut desc) };
        if desc.Format != DXGI_FORMAT_B8G8R8A8_UNORM {
            return None;
        }
        let src_w = (size.Width.max(1) as u32).min(desc.Width);
        let src_h = (size.Height.max(1) as u32).min(desc.Height);
        if dst.0 >= src_w && dst.1 >= src_h {
            return None;
        }
        if !scaler.as_ref().is_some_and(|s| s.matches(src_w, src_h, dst.0, dst.1)) {
            *scaler = GpuScaler::new(&self.device, &self.context, src_w, src_h, dst.0, dst.1);
        }
        let out_tex = scaler.as_ref()?.blit(texture, src_w, src_h)?;
        let out_size = SizeInt32 {
            Width: dst.0 as i32,
            Height: dst.1 as i32,
        };
        Some(self.read(out_tex, out_size, staging))
    }

    /// Read `texture` back through the caller's staging texture, created
    /// (or recreated after a layout change) here.
    fn read(
        &self,
        texture: &ID3D11Texture2D,
        size: SizeInt32,
        staging: &mut Option<StagingTexture>,
    ) -> Result<Bgra, String> {
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        // SAFETY: valid out pointer; the staging texture is reused when its
        // geometry/format matches, copied, mapped and unmapped on this thread,
        // and read only while mapped.
        unsafe {
            texture.GetDesc(&mut desc);
            if desc.Width == 0 || desc.Height == 0 {
                return Err("capture: empty texture".into());
            }
            let key = StagingKey {
                width: desc.Width,
                height: desc.Height,
                mip_levels: desc.MipLevels,
                array_size: desc.ArraySize,
                format: desc.Format.0,
                sample_count: desc.SampleDesc.Count,
                sample_quality: desc.SampleDesc.Quality,
            };
            if !staging.as_ref().is_some_and(|s| s.key.matches(&key)) {
                desc.Usage = D3D11_USAGE_STAGING;
                desc.BindFlags = 0;
                desc.CPUAccessFlags = D3D11_CPU_ACCESS_READ.0 as u32;
                desc.MiscFlags = 0;
                let mut created: Option<ID3D11Texture2D> = None;
                self.device
                    .CreateTexture2D(&desc, None, Some(&mut created))
                    .map_err(err("staging texture"))?;
                let texture = created.ok_or("capture: no staging texture")?;
                *staging = Some(StagingTexture { key, texture });
            }
            let staging = &staging.as_ref().ok_or("capture: no staging texture")?.texture;
            self.context.CopyResource(staging, texture);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            self.context
                .Map(staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .map_err(err("map"))?;
            let w = (size.Width.max(1) as u32).min(desc.Width);
            let h = (size.Height.max(1) as u32).min(desc.Height);
            let pitch = mapped.RowPitch as usize;
            let row = w as usize * 4;
            // D3D11 guarantees `pitch` bytes per row except the last, which
            // may end right after its pixels: never claim more than that.
            let len = if mapped.pData.is_null() || h == 0 || row == 0 || pitch < row {
                None
            } else {
                pitch.checked_mul(h as usize - 1).and_then(|v| v.checked_add(row))
            };
            let img = match len {
                None => Err("capture: short texture readback".into()),
                Some(len) => {
                    let bytes = std::slice::from_raw_parts(mapped.pData as *const u8, len);
                    Bgra::from_rows(w, h, pitch, bytes)
                }
            };
            self.context.Unmap(staging, 0);
            img
        }
    }
}

/// Drain a WGC frame pool keeping only the newest frame. A null interface
/// (`S_OK` / `Error::empty`) means the pool is empty; any other error closes
/// drained frames and returns the error so callers invalidate stale pixels (#2548).
fn drain_frames<T>(
    mut next: impl FnMut() -> windows::core::Result<T>,
    mut close: impl FnMut(T),
) -> windows::core::Result<Option<T>> {
    let mut newest = None;
    loop {
        match next() {
            Ok(frame) => {
                if let Some(old) = newest.replace(frame) {
                    close(old);
                }
            }
            Err(e) if e.code() == S_OK => return Ok(newest),
            Err(e) => {
                if let Some(frame) = newest {
                    close(frame);
                }
                return Err(e);
            }
        }
    }
}

/// One open capture: an item (monitor or window), its frame pool and session,
/// and the last frame (Windows only sends a frame when something changed).
struct Stream {
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    size: SizeInt32,
    last: Option<Bgra>,
    /// Instant recorded on WGC's free-threaded capture worker when the newest
    /// frame entered the pool, before `grab()` drained it (#1733).
    arrived: Arc<Mutex<Option<Instant>>>,
    arrived_token: Option<i64>,
    /// Acquisition instant of `last`.
    captured_at: Option<Instant>,
    /// Kept per stream: Private mode reads windows of different sizes in
    /// turn, and one shared texture would be recreated on every read.
    staging: Option<StagingTexture>,
    /// Optional GPU VideoProcessor scaler used on 2K/4K full-screen monitors.
    gpu_scaler: Option<GpuScaler>,
    gpu_scaler_disabled: bool,
}

impl Stream {
    fn open(d3d: &D3d, item: GraphicsCaptureItem) -> Result<Stream, String> {
        let size = item.Size().map_err(err("item size"))?;
        let pool = create_free_threaded(d3d.winrt()?, FORMAT, 2, size)?;
        let arrived: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let slot = arrived.clone();
        let handler = TypedEventHandler::<Direct3D11CaptureFramePool, IInspectable>::new(move |_, _| {
            if let Ok(mut guard) = slot.lock() {
                *guard = Some(Instant::now());
            }
            Ok(())
        });
        let arrived_token = pool.FrameArrived(&handler).ok();
        let session = pool.CreateCaptureSession(&item).map_err(err("session"))?;
        session.StartCapture().map_err(err("start"))?;
        Ok(Stream {
            pool,
            session,
            size,
            last: None,
            arrived,
            arrived_token,
            captured_at: None,
            staging: None,
            gpu_scaler: None,
            gpu_scaler_disabled: false,
        })
    }

    /// The newest frame: drain what Windows queued, keep the last, read it
    /// back. Waits for the first frame; later, an unchanged screen reuses the
    /// previous one. The bool is true when a new frame arrived from Windows
    /// this call (new pixels that must be encoded again).
    fn latest(&mut self, d3d: &D3d) -> Result<(&Bgra, bool), String> {
        self.latest_scaled(d3d, false)
    }

    fn latest_scaled(&mut self, d3d: &D3d, allow_gpu_downscale: bool) -> Result<(&Bgra, bool), String> {
        let deadline = Instant::now()
            + if self.last.is_none() {
                FIRST_FRAME_WAIT
            } else {
                Duration::ZERO
            };
        let mut changed = false;
        loop {
            let polled_at = Instant::now();
            let newest = drain_frames(
                || self.pool.TryGetNextFrame(),
                |frame| {
                    let _ = frame.Close();
                },
            )
            .inspect_err(|_| {
                self.last = None;
                self.captured_at = None;
            })
            .map_err(err("next frame"))?;
            if let Some(f) = newest {
                let arrived_at = self
                    .arrived
                    .lock()
                    .ok()
                    .and_then(|mut g| g.take())
                    .map_or(polled_at, |t| t.min(polled_at));
                // A failed read consumes the update: an empty poll afterwards
                // must not present the previous pixels as current (#2548).
                let previous = self.last.take();
                let previous_at = self.captured_at.take();
                // Always Close() the WinRT frame even on `?` errors, so the 2-slot
                // Direct3D11CaptureFramePool never leaks a buffer slot.
                struct FrameGuard(Direct3D11CaptureFrame);
                impl Drop for FrameGuard {
                    fn drop(&mut self) {
                        let _ = self.0.Close();
                    }
                }
                let f = FrameGuard(f);
                let content = f.0.ContentSize().map_err(err("content size"))?;
                if !frame::has_pixels(content.Width, content.Height) {
                    // A minimized or mid-resize window sends an empty frame:
                    // skip it (Recreate would fail with E_INVALIDARG) and keep
                    // the last frame, as for an unchanged screen.
                    drop(f);
                    self.last = previous;
                    self.captured_at = previous_at;
                } else {
                    let surface = f.0.Surface().map_err(err("surface"))?;
                    let access: IDirect3DDxgiInterfaceAccess = surface.cast().map_err(err("surface access"))?;
                    // SAFETY: the surface wraps a D3D11 texture on our device.
                    let texture: ID3D11Texture2D = unsafe { access.GetInterface() }.map_err(err("texture"))?;
                    let fitted = frame::fitted_size(content.Width as u32, content.Height as u32, frame::MAX_EDGE);
                    let img = if allow_gpu_downscale
                        && !self.gpu_scaler_disabled
                        && (fitted.0 < content.Width as u32 || fitted.1 < content.Height as u32)
                    {
                        match d3d.try_read_scaled(&texture, content, fitted, &mut self.gpu_scaler, &mut self.staging) {
                            Some(res) => res,
                            None => {
                                self.gpu_scaler = None;
                                self.gpu_scaler_disabled = true;
                                d3d.read(&texture, content, &mut self.staging)
                            }
                        }
                    } else {
                        d3d.read(&texture, content, &mut self.staging)
                    };
                    drop(f);
                    if content.Width != self.size.Width || content.Height != self.size.Height {
                        // The window or monitor changed size: new buffers for the next frames.
                        self.pool
                            .Recreate(d3d.winrt()?, FORMAT, 2, content)
                            .map_err(err("recreate"))?;
                        self.size = content;
                    }
                    self.last = Some(img?);
                    self.captured_at = Some(arrived_at);
                    changed = true;
                }
            }
            if self.last.is_some() || Instant::now() >= deadline {
                break;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        let last = self
            .last
            .as_ref()
            .ok_or_else(|| "capture: Windows.Graphics.Capture sent no frame".to_string())?;
        Ok((last, changed))
    }
}

impl Drop for Stream {
    fn drop(&mut self) {
        if let Some(token) = self.arrived_token {
            let _ = self.pool.RemoveFrameArrived(token);
        }
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

pub(crate) type DisplayHandle = HMONITOR;
type Monitor = display::Monitor<HMONITOR>;

unsafe extern "system" fn collect_monitor(m: HMONITOR, _: HDC, _: *mut RECT, lparam: LPARAM) -> BOOL {
    // SAFETY: lparam is the &mut Vec<(HMONITOR, bool, RECT)> passed below.
    let out = unsafe { &mut *(lparam.0 as *mut Vec<(HMONITOR, bool, RECT)>) };
    let mut info = MONITORINFO {
        cbSize: size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    // SAFETY: valid monitor handle from the enumeration and a sized struct.
    if !unsafe { GetMonitorInfoW(m, &mut info) }.as_bool() {
        // A partial list could give another monitor the requested number (#1308).
        out.clear();
        return BOOL(0);
    }
    out.push((m, info.dwFlags & MONITORINFOF_PRIMARY != 0, info.rcMonitor));
    BOOL(1)
}

/// Monitors, the primary first: display 1 is the primary monitor.
fn monitors() -> Vec<Monitor> {
    let mut found: Vec<(HMONITOR, bool, RECT)> = Vec::new();
    // SAFETY: the callback only pushes into `found`, which outlives the call.
    let ok = unsafe { EnumDisplayMonitors(None, None, Some(collect_monitor), LPARAM(&mut found as *mut _ as isize)) };
    if !ok.as_bool() {
        return Vec::new();
    }
    found.sort_by_key(|(_, primary, r)| (!primary, r.left, r.top));
    found
        .into_iter()
        .map(|(handle, _, r)| Monitor {
            handle,
            rect: [r.left, r.top, r.right, r.bottom],
        })
        .collect()
}

pub(crate) fn list_displays() -> Result<(), String> {
    let layout = monitors();
    if layout.is_empty() {
        return Err("cannot read the monitor layout".into());
    }
    for (i, m) in layout.iter().enumerate() {
        println!("{}", display::describe(i, m.rect));
    }
    Ok(())
}

pub(crate) fn select_display(number: u32) -> Result<DisplayHandle, String> {
    display::select(&monitors(), number)
}

/// Human-readable list of connected displays (primary first) for Settings and `--doctor`.
pub(crate) fn display_labels() -> Vec<String> {
    display::labels(&monitors())
}

/// Physical bounding rectangles `[left, top, right, bottom]` of connected displays (primary first).
pub(crate) fn display_rects() -> Vec<[i32; 4]> {
    monitors().into_iter().map(|m| m.rect).collect()
}

/// Select the monitor currently containing the OS mouse pointer (falling back to primary).
pub(crate) fn select_display_at_cursor() -> Option<DisplayHandle> {
    let layout = monitors();
    let mut pt = POINT::default();
    // SAFETY: plain read of cursor position in physical screen coordinates.
    if unsafe { GetCursorPos(&mut pt) }.is_ok() {
        display::select_at_point(&layout, pt.x, pt.y)
    } else {
        layout.first().map(|m| m.handle)
    }
}

/// Full-screen fallback stream backed by DXGI Desktop Duplication
/// (`IDXGIOutput1::DuplicateOutput`). Handles hybrid multi-GPU adapters,
/// display rotation, timeout reuse, and `DXGI_ERROR_ACCESS_LOST` recovery.
struct DuplStream {
    d3d: D3d,
    dupl: IDXGIOutputDuplication,
    rotation_cw_deg: u16,
    last: Option<Bgra>,
    captured_at: Option<Instant>,
    staging: Option<StagingTexture>,
}

enum DuplError {
    AccessLost,
    Fatal(String),
}

impl DuplStream {
    fn open(monitor: HMONITOR) -> Result<DuplStream, String> {
        // SAFETY: standard DXGI factory/adapter/output enumeration.
        let factory: IDXGIFactory1 = unsafe { CreateDXGIFactory1() }.map_err(err("DXGI factory"))?;
        let mut adapter_idx = 0u32;
        loop {
            // SAFETY: enumerating adapters sequentially until DXGI_ERROR_NOT_FOUND.
            let adapter = match unsafe { factory.EnumAdapters1(adapter_idx) } {
                Ok(a) => a,
                Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                Err(e) => return Err(err("DXGI adapter")(e)),
            };
            adapter_idx += 1;
            let mut output_idx = 0u32;
            loop {
                // SAFETY: enumerating outputs sequentially until DXGI_ERROR_NOT_FOUND.
                let output = match unsafe { adapter.EnumOutputs(output_idx) } {
                    Ok(o) => o,
                    Err(e) if e.code() == DXGI_ERROR_NOT_FOUND => break,
                    Err(e) => return Err(err("DXGI output")(e)),
                };
                output_idx += 1;
                // SAFETY: valid IDXGIOutput.
                let desc = unsafe { output.GetDesc() }.map_err(err("DXGI output desc"))?;
                if desc.Monitor != monitor {
                    continue;
                }
                let rotation_cw_deg = match desc.Rotation {
                    DXGI_MODE_ROTATION_ROTATE90 => 90,
                    DXGI_MODE_ROTATION_ROTATE180 => 180,
                    DXGI_MODE_ROTATION_ROTATE270 => 270,
                    _ => 0,
                };
                let base_adapter: IDXGIAdapter = adapter.cast().map_err(err("DXGI adapter cast"))?;
                let d3d = D3d::create(Some(&base_adapter), false)?;
                let output1: IDXGIOutput1 = output.cast().map_err(err("IDXGIOutput1"))?;
                // SAFETY: `d3d.device` was created on the exact adapter owning `output1`.
                let dupl = unsafe { output1.DuplicateOutput(&d3d.device) }.map_err(err("DXGI DuplicateOutput"))?;
                return Ok(DuplStream {
                    d3d,
                    dupl,
                    rotation_cw_deg,
                    last: None,
                    captured_at: None,
                    staging: None,
                });
            }
        }
        Err("capture: DXGI could not find an output matching the selected monitor".into())
    }

    fn latest(&mut self, expected_size: [u32; 2]) -> Result<(&Bgra, bool), DuplError> {
        let now = Instant::now();
        let deadline = now
            + if self.last.is_none() {
                FIRST_FRAME_WAIT
            } else {
                Duration::ZERO
            };
        // Give DWM briefly (500 ms) on the first frame to deliver a real
        // present instead of a pointer-only packet, without stalling a static screen.
        let first_present_wait = now + Duration::from_millis(500);
        let mut changed = false;
        loop {
            let timeout_ms = if self.last.is_none() { 100 } else { 0 };
            let mut info = DXGI_OUTDUPL_FRAME_INFO::default();
            let mut resource: Option<IDXGIResource> = None;
            // SAFETY: out pointers are valid for the call.
            match unsafe { self.dupl.AcquireNextFrame(timeout_ms, &mut info, &mut resource) } {
                Ok(()) => {
                    struct ReleaseGuard<'a>(&'a IDXGIOutputDuplication);
                    impl Drop for ReleaseGuard<'_> {
                        fn drop(&mut self) {
                            // SAFETY: releases the frame acquired just above.
                            let _ = unsafe { self.0.ReleaseFrame() };
                        }
                    }
                    let _guard = ReleaseGuard(&self.dupl);
                    let no_desktop_update = info.LastPresentTime == 0 && info.AccumulatedFrames == 0;
                    if no_desktop_update {
                        if self.last.is_some() {
                            // Pointer-only update: keep the previous desktop image without GPU readback.
                            break;
                        }
                        if Instant::now() < first_present_wait {
                            continue;
                        }
                    }
                    let resource =
                        resource.ok_or_else(|| DuplError::Fatal("capture: DXGI returned no resource".into()))?;
                    let texture: ID3D11Texture2D =
                        resource.cast().map_err(|e| DuplError::Fatal(err("DXGI texture")(e)))?;
                    let mut desc = D3D11_TEXTURE2D_DESC::default();
                    // SAFETY: valid texture and out descriptor.
                    unsafe { texture.GetDesc(&mut desc) };
                    let raw = self
                        .d3d
                        .read(
                            &texture,
                            SizeInt32 {
                                Width: desc.Width as i32,
                                Height: desc.Height as i32,
                            },
                            &mut self.staging,
                        )
                        .map_err(DuplError::Fatal)?;
                    let upright = frame::orient_dxgi_frame(&raw, self.rotation_cw_deg, expected_size);
                    self.last = Some(upright);
                    self.captured_at = Some(Instant::now());
                    changed = true;
                    break;
                }
                Err(e) if e.code() == DXGI_ERROR_WAIT_TIMEOUT => {
                    if self.last.is_some() || Instant::now() >= deadline {
                        break;
                    }
                }
                Err(e) if e.code() == DXGI_ERROR_ACCESS_LOST => return Err(DuplError::AccessLost),
                Err(e) => return Err(DuplError::Fatal(err("DXGI acquire")(e))),
            }
        }
        let last = self
            .last
            .as_ref()
            .ok_or_else(|| DuplError::Fatal("capture: DXGI Desktop Duplication sent no frame".into()))?;
        Ok((last, changed))
    }
}

/// Last-resort full-screen capture through GDI `BitBlt` + top-down 32-bit
/// `GetDIBits` when neither WGC nor DXGI Desktop Duplication can run.
fn gdi_capture(rect: [i32; 4]) -> Result<Bgra, String> {
    let w = (rect[2] - rect[0]).max(0) as u32;
    let h = (rect[3] - rect[1]).max(0) as u32;
    if w == 0 || h == 0 {
        return Err("capture: GDI empty monitor bounds".into());
    }
    let byte_len = (w as usize)
        .checked_mul(h as usize)
        .and_then(|px| px.checked_mul(4))
        .ok_or("capture: GDI frame dimensions overflow")?;

    struct ScreenDc(HDC);
    impl Drop for ScreenDc {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: matches GetDC(None).
                let _ = unsafe { ReleaseDC(None, self.0) };
            }
        }
    }
    struct MemDc(HDC);
    impl Drop for MemDc {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: matches CreateCompatibleDC.
                let _ = unsafe { DeleteDC(self.0) };
            }
        }
    }
    struct BitmapGuard(HBITMAP);
    impl Drop for BitmapGuard {
        fn drop(&mut self) {
            if !self.0.is_invalid() {
                // SAFETY: matches CreateCompatibleBitmap.
                let _ = unsafe { DeleteObject(self.0.into()) };
            }
        }
    }
    struct SelectGuard {
        dc: HDC,
        prev: HGDIOBJ,
    }
    impl Drop for SelectGuard {
        fn drop(&mut self) {
            if !self.prev.is_invalid() {
                // SAFETY: restores the previous bitmap before deleting our bitmap and DC.
                let _ = unsafe { SelectObject(self.dc, self.prev) };
            }
        }
    }

    // SAFETY: GetDC(None) returns the virtual desktop DC; every handle is freed by RAII guards.
    let screen = ScreenDc(unsafe { GetDC(None) });
    if screen.0.is_invalid() {
        return Err("capture: GDI GetDC failed".into());
    }
    // SAFETY: valid screen DC.
    let mem = MemDc(unsafe { CreateCompatibleDC(Some(screen.0)) });
    if mem.0.is_invalid() {
        return Err("capture: GDI CreateCompatibleDC failed".into());
    }
    // SAFETY: valid screen DC and positive dimensions.
    let bmp = BitmapGuard(unsafe { CreateCompatibleBitmap(screen.0, w as i32, h as i32) });
    if bmp.0.is_invalid() {
        return Err("capture: GDI CreateCompatibleBitmap failed".into());
    }
    // SAFETY: `mem` and `bmp` outlive `selected` (reverse drop order).
    let prev = unsafe { SelectObject(mem.0, bmp.0.into()) };
    if prev.is_invalid() {
        return Err("capture: GDI SelectObject failed".into());
    }
    let _selected = SelectGuard { dc: mem.0, prev };
    // SAFETY: valid source and destination DCs and coordinates.
    unsafe {
        BitBlt(
            mem.0,
            0,
            0,
            w as i32,
            h as i32,
            Some(screen.0),
            rect[0],
            rect[1],
            SRCCOPY | CAPTUREBLT,
        )
    }
    .map_err(err("GDI BitBlt"))?;
    // Per Win32 GetDIBits contract, `bmp` must not be selected into a DC during GetDIBits.
    drop(_selected);

    let mut bmi = BITMAPINFO {
        bmiHeader: BITMAPINFOHEADER {
            biSize: size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: w as i32,
            // Negative height requests a top-down 32-bit BGRA DIB.
            biHeight: -(h as i32),
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB.0,
            ..Default::default()
        },
        ..Default::default()
    };
    let mut data = vec![0u8; byte_len];
    // SAFETY: `data` holds exactly `w * h * 4` bytes matching `bmi`, and `bmp` is deselected.
    let rows = unsafe {
        GetDIBits(
            mem.0,
            bmp.0,
            0,
            h,
            Some(data.as_mut_ptr() as *mut _),
            &mut bmi,
            DIB_RGB_COLORS,
        )
    };
    if rows <= 0 || rows as u32 != h {
        return Err(format!("capture: GDI GetDIBits copied {rows} of {h} rows"));
    }
    Ok(Bgra {
        width: w,
        height: h,
        data,
    })
}

enum Grabber {
    Wgc {
        d3d: D3d,
        /// Open streams: monitors keyed by -(display id), windows by HWND.
        streams: HashMap<isize, Stream>,
        /// True only for full-screen `--capture=fallback`: allows transitioning
        /// to DXGI -> GDI if WGC fails at runtime despite `IsSupported() == true`.
        allow_fallback: bool,
    },
    Dxgi {
        /// Open duplication streams keyed by -(display id).
        streams: HashMap<isize, DuplStream>,
        /// True for `--capture=fallback` (may fall back to GDI if DuplicateOutput fails).
        allow_gdi_fallback: bool,
    },
    Gdi,
}

/// Everything a frame's pixels depend on besides whether a source stream
/// produced a new frame. Equal keys with an unchanged source can reuse the
/// last encoded frame. Includes `mask` so any password-field change always
/// re-encodes instead of reusing an unmasked JPEG.
#[derive(PartialEq)]
enum GrabKey {
    Full {
        display: u32,
        region: [f64; 4],
        mask: Vec<[f64; 4]>,
    },
    Private {
        target: TargetBinding,
        region: [f64; 4],
        mask: Vec<[f64; 4]>,
        /// One entry per composited layer: window, its rect and the kept
        /// part, bottom first.
        layers: Vec<(isize, [f64; 4], [f64; 4])>,
    },
}

pub struct WinCapture {
    grabber: Grabber,
    jpeg: Jpeg,
    monitors: Vec<Monitor>,
    /// Explicit full-screen selection (`--display N`, #1308).
    selected: Option<DisplayHandle>,
    /// Private display ids are tied to these handles, even after a layout change (#1289).
    private_handles: Option<Vec<isize>>,
    /// Private mode: the bound app instance. None: full screen only.
    target: Option<TargetBinding>,
    /// The last encoded frame and what it was encoded for.
    last: FrameCache<GrabKey>,
    /// The window list probed once per capture cycle and reused by the
    /// Private-mode grab of the same cycle; cleared at refresh and after use.
    windows_cache: RefCell<Option<Vec<(isize, WindowInfo)>>>,
}

impl WinCapture {
    pub fn new(target: Option<TargetBinding>) -> Result<WinCapture, String> {
        Self::new_with_mode(target, CaptureMode::Wgc)
    }

    pub fn new_with_mode(target: Option<TargetBinding>, mode: CaptureMode) -> Result<WinCapture, String> {
        Self::new_with_mode_on_display(target, mode, None)
    }

    pub(crate) fn new_with_mode_on_display(
        target: Option<TargetBinding>,
        mode: CaptureMode,
        selected: Option<DisplayHandle>,
    ) -> Result<WinCapture, String> {
        if selected.is_some() && target.is_some() {
            return Err("a Private session selects its own monitor".into());
        }
        let mut session = 0u32;
        // SAFETY: plain out-parameter call on this process's own id.
        let session = unsafe { ProcessIdToSessionId(GetCurrentProcessId(), &mut session) }
            .ok()
            .map(|_| session);
        let consent = super::consent_status("graphicsCaptureProgrammatic");
        let private = target.is_some();
        // Skip loading GraphicsCapture.dll / WinRT when Session 0, privacy denial,
        // or explicit DXGI/GDI already decides the outcome.
        let supported = if frame::should_probe_wgc(mode, session, consent.is_ok()) {
            is_supported()
        } else {
            Ok(false)
        };
        let wgc_skip_reason = match &supported {
            Ok(true) => None,
            Ok(false) => Some("IsSupported returned false".to_string()),
            Err(e) => Some(e.clone()),
        };
        let backend = frame::select_capture_backend_with_consent(mode, session, consent, supported, private)?;
        let mut monitors = monitors();
        display::restrict(&mut monitors, selected);
        if monitors.is_empty() {
            return Err("capture: no matching monitor".into());
        }
        let allow_fallback = mode == CaptureMode::Fallback && !private;
        let grabber = match backend {
            CaptureBackend::Wgc => match D3d::new() {
                Ok(d3d) => Grabber::Wgc {
                    d3d,
                    streams: HashMap::new(),
                    allow_fallback,
                },
                Err(why) if allow_fallback => {
                    eprintln!(
                        "capture: WGC D3D11 init failed ({why}); switching to DXGI Desktop Duplication fallback \
                         (full screen only; no Windows yellow border)"
                    );
                    Grabber::Dxgi {
                        streams: HashMap::new(),
                        allow_gdi_fallback: true,
                    }
                }
                Err(why) => return Err(frame::annotate_wgc_runtime_error(why, private)),
            },
            CaptureBackend::Dxgi => {
                let allow_gdi_fallback = mode == CaptureMode::Fallback;
                if allow_gdi_fallback && let Some(why) = wgc_skip_reason {
                    eprintln!(
                        "capture: Windows.Graphics.Capture unavailable ({why}); using DXGI Desktop Duplication \
                         fallback (full screen only; no Windows yellow border)"
                    );
                } else {
                    eprintln!(
                        "capture: using DXGI Desktop Duplication fallback (full screen only; no Windows yellow border)"
                    );
                }
                Grabber::Dxgi {
                    streams: HashMap::new(),
                    allow_gdi_fallback,
                }
            }
            CaptureBackend::Gdi => {
                eprintln!("capture: using GDI BitBlt fallback (full screen only; no Windows yellow border)");
                Grabber::Gdi
            }
        };
        Ok(WinCapture {
            grabber,
            jpeg: Jpeg::new()?,
            private_handles: target.map(|_| monitors.iter().map(|m| m.handle.0 as isize).collect()),
            monitors,
            selected,
            target,
            last: FrameCache::new(),
            windows_cache: RefCell::new(None),
        })
    }

    fn interop() -> Result<IGraphicsCaptureItemInterop, String> {
        windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().map_err(err("interop"))
    }

    /// Re-enumerate monitors and drop streams whose layout moved (#748).
    /// The session calls this at the top of every capture cycle, so
    /// bounds, the display list and the frame crop can never disagree
    /// with live window/input coordinates. Cheap (EnumDisplayMonitors
    /// only); a failed enumeration keeps the last known layout.
    fn refresh_layout(&mut self) {
        // The cycle starts here: the next window read must be fresh.
        self.windows_cache.borrow_mut().take();
        let mut fresh = monitors();
        display::restrict(&mut fresh, self.selected);
        // Only full screen without an explicit --display can reuse the last layout if enumeration fails (#1289, #1308).
        if fresh.is_empty() && self.target.is_none() && self.selected.is_none() {
            return;
        }
        let old_pairs: Vec<(isize, [i32; 4])> = self.monitors.iter().map(|m| (m.handle.0 as isize, m.rect)).collect();
        let new_pairs: Vec<(isize, [i32; 4])> = fresh.iter().map(|m| (m.handle.0 as isize, m.rect)).collect();
        let stale = winlist::stale_monitor_keys(&old_pairs, &new_pairs);
        match &mut self.grabber {
            Grabber::Wgc { streams, .. } => {
                for key in stale {
                    streams.remove(&key);
                }
            }
            Grabber::Dxgi { streams, .. } => {
                for key in stale {
                    streams.remove(&key);
                }
            }
            Grabber::Gdi => {}
        }
        if old_pairs != new_pairs {
            self.last.clear();
        }
        self.monitors = fresh;
    }

    /// The window list for this capture cycle: `windows()` fills the cache
    /// and `grab` takes it, so `plan_capture` and the Private capture share one
    /// `EnumWindows`/probe pass. Without a cached read it probes fresh.
    fn cycle_windows(&self) -> Vec<(isize, WindowInfo)> {
        if let Some(cached) = self.windows_cache.borrow().as_ref() {
            return cached.clone();
        }
        let fresh = probe::windows();
        *self.windows_cache.borrow_mut() = Some(fresh.clone());
        fresh
    }

    fn take_windows(&self) -> Vec<(isize, WindowInfo)> {
        self.windows_cache.borrow_mut().take().unwrap_or_else(probe::windows)
    }

    fn grab_monitor_frame(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        self.refresh_layout();
        let m = *self
            .monitors
            .get(display.wrapping_sub(1) as usize)
            .ok_or("capture: unknown display")?;
        let stream_key = -(display as isize);
        let origin = [m.rect[0] as f64, m.rect[1] as f64];
        let expected_size = [
            (m.rect[2] - m.rect[0]).max(0) as u32,
            (m.rect[3] - m.rect[1]).max(0) as u32,
        ];
        let before_pm = probe::password_manager_windows();
        let mut effective_mask = plan.mask.clone();
        effective_mask.extend(before_pm.iter().copied());
        let cache_key = GrabKey::Full {
            display,
            region: plan.region,
            mask: effective_mask.clone(),
        };
        let mut checked_consent = false;
        loop {
            // Re-verify Windows privacy & Group Policy consent before every non-WGC
            // frame so turning off screen capture mid-session fails closed immediately
            // instead of continuing via DXGI/GDI.
            if !checked_consent && !matches!(self.grabber, Grabber::Wgc { .. }) {
                checked_consent = true;
                if let Err(denial) = super::consent_status("graphicsCaptureProgrammatic") {
                    return Err(denial.capture_message().into());
                }
            }
            enum Transition {
                ToDxgi(String),
                ToGdi(String),
            }
            let transition = match &mut self.grabber {
                Grabber::Wgc {
                    d3d,
                    streams,
                    allow_fallback,
                } => {
                    let can_fallback = *allow_fallback;
                    let wgc_res: Result<bool, String> = (|| {
                        if let Entry::Vacant(e) = streams.entry(stream_key) {
                            // SAFETY: a monitor handle from EnumDisplayMonitors.
                            let item: GraphicsCaptureItem =
                                unsafe { Self::interop()?.CreateForMonitor(m.handle) }.map_err(err("monitor item"))?;
                            e.insert(Stream::open(d3d, item)?);
                        }
                        match streams.get_mut(&stream_key).unwrap().latest_scaled(d3d, true) {
                            Ok((_, changed)) => Ok(changed),
                            Err(e) => {
                                streams.remove(&stream_key);
                                Err(e)
                            }
                        }
                    })();
                    match wgc_res {
                        Ok(changed) => {
                            if let Some(frame) = self.last.reuse(&cache_key, changed) {
                                return Ok(frame);
                            }
                            let stream = streams
                                .get(&stream_key)
                                .ok_or_else(|| "capture: Windows.Graphics.Capture sent no frame".to_string())?;
                            let img = stream
                                .last
                                .as_ref()
                                .ok_or_else(|| "capture: Windows.Graphics.Capture sent no frame".to_string())?;
                            let mut img = frame::crop_scaled(img, origin, expected_size, plan.region)?;
                            let after_pm = probe::password_manager_windows();
                            let frame_mask = merge_masks(&effective_mask, &after_pm);
                            frame::mask_scaled(&mut img, plan.region, &frame_mask);
                            let frame = encode(&self.jpeg, img, None, stream.captured_at)?;
                            if before_pm == after_pm {
                                self.last.remember(cache_key, &frame);
                            } else {
                                self.last.clear();
                            }
                            return Ok(frame);
                        }
                        Err(why) if can_fallback => Transition::ToDxgi(why),
                        Err(why) => return Err(frame::annotate_wgc_runtime_error(why, false)),
                    }
                }
                Grabber::Dxgi {
                    streams,
                    allow_gdi_fallback,
                } => {
                    let can_gdi = *allow_gdi_fallback;
                    let mut open_err: Option<String> = None;
                    for attempt in 0..2 {
                        if let Entry::Vacant(entry) = streams.entry(stream_key) {
                            match DuplStream::open(m.handle) {
                                Ok(s) => {
                                    entry.insert(s);
                                }
                                Err(e) => {
                                    open_err = Some(e);
                                    break;
                                }
                            }
                        }
                        match streams.get_mut(&stream_key).unwrap().latest(expected_size) {
                            Ok((_, changed)) => {
                                if let Some(frame) = self.last.reuse(&cache_key, changed) {
                                    return Ok(frame);
                                }
                                let stream = streams
                                    .get(&stream_key)
                                    .ok_or_else(|| "capture: DXGI Desktop Duplication sent no frame".to_string())?;
                                let img = stream
                                    .last
                                    .as_ref()
                                    .ok_or_else(|| "capture: DXGI Desktop Duplication sent no frame".to_string())?;
                                let mut img = frame::crop(img, origin, plan.region)?;
                                let after_pm = probe::password_manager_windows();
                                let frame_mask = merge_masks(&effective_mask, &after_pm);
                                frame::mask(&mut img, plan.region, &frame_mask);
                                let frame = encode(&self.jpeg, img, None, stream.captured_at)?;
                                if before_pm == after_pm {
                                    self.last.remember(cache_key, &frame);
                                } else {
                                    self.last.clear();
                                }
                                return Ok(frame);
                            }
                            Err(DuplError::AccessLost) if attempt == 0 => {
                                streams.remove(&stream_key);
                                continue;
                            }
                            Err(DuplError::AccessLost) => {
                                streams.remove(&stream_key);
                                open_err = Some("capture: DXGI access lost".into());
                                break;
                            }
                            Err(DuplError::Fatal(e)) => {
                                streams.remove(&stream_key);
                                open_err = Some(e);
                                break;
                            }
                        }
                    }
                    let why = open_err.unwrap_or_else(|| "capture: DXGI Desktop Duplication failed".into());
                    if !can_gdi {
                        return Err(why);
                    }
                    Transition::ToGdi(why)
                }
                Grabber::Gdi => {
                    let img = gdi_capture(m.rect)?;
                    let mut img = frame::crop(&img, origin, plan.region)?;
                    let after_pm = probe::password_manager_windows();
                    let frame_mask = merge_masks(&effective_mask, &after_pm);
                    frame::mask(&mut img, plan.region, &frame_mask);
                    self.last.clear();
                    return encode(&self.jpeg, img, None, None);
                }
            };
            self.last.clear();
            // Re-verify consent BEFORE logging a fallback transition so a live
            // privacy revocation fails closed without misleading "switching to ..." noise.
            if !checked_consent {
                checked_consent = true;
                if let Err(denial) = super::consent_status("graphicsCaptureProgrammatic") {
                    return Err(denial.capture_message().into());
                }
            }
            match transition {
                Transition::ToDxgi(why) => {
                    eprintln!(
                        "capture: WGC runtime failure ({why}); switching to DXGI Desktop Duplication fallback \
                         (full screen only; no Windows yellow border)"
                    );
                    self.grabber = Grabber::Dxgi {
                        streams: HashMap::new(),
                        allow_gdi_fallback: true,
                    };
                }
                Transition::ToGdi(why) => {
                    eprintln!(
                        "capture: DXGI fallback failed ({why}); switching to GDI BitBlt (no Windows yellow border)"
                    );
                    self.grabber = Grabber::Gdi;
                }
            }
        }
    }

    fn session_monitors(&self) -> impl Iterator<Item = (u32, &Monitor)> {
        self.monitors.iter().enumerate().filter_map(|(i, m)| {
            let id = winlist::display_id(self.private_handles.as_deref(), i, m.handle.0 as isize)?;
            Some((id, m))
        })
    }

    fn window_stream<'a>(
        d3d: &D3d,
        streams: &'a mut HashMap<isize, Stream>,
        hwnd: isize,
    ) -> Result<(&'a Bgra, bool), String> {
        if let Entry::Vacant(e) = streams.entry(hwnd) {
            // SAFETY: a top-level window handle of the bound target, checked by the caller.
            let item: GraphicsCaptureItem =
                unsafe { Self::interop()?.CreateForWindow(probe::hwnd(hwnd)) }.map_err(err("window item"))?;
            e.insert(Stream::open(d3d, item)?);
        }
        let changed = match streams.get_mut(&hwnd).unwrap().latest(d3d) {
            Ok((_, changed)) => changed,
            Err(e) => {
                streams.remove(&hwnd);
                return Err(e);
            }
        };
        let img = streams
            .get(&hwnd)
            .and_then(|s| s.last.as_ref())
            .ok_or_else(|| "capture: Windows.Graphics.Capture sent no frame".to_string())?;
        Ok((img, changed))
    }
}

fn merge_masks(base: &[[f64; 4]], extra: &[[f64; 4]]) -> Vec<[f64; 4]> {
    let mut out = base.to_vec();
    for rect in extra {
        if !out.contains(rect) {
            out.push(*rect);
        }
    }
    out
}

fn encode(jpeg: &Jpeg, img: Bgra, owner: Option<TargetBinding>, captured_at: Option<Instant>) -> Result<Frame, String> {
    let img = frame::fit(img, frame::MAX_EDGE);
    Ok(Frame {
        jpeg: jpeg.encode(&img)?,
        width: img.width,
        height: img.height,
        owner,
        captured_at,
    })
}

fn intersect(a: [f64; 4], b: [f64; 4]) -> Option<[f64; 4]> {
    let x1 = a[0].max(b[0]);
    let y1 = a[1].max(b[1]);
    let x2 = (a[0] + a[2]).min(b[0] + b[2]);
    let y2 = (a[1] + a[3]).min(b[1] + b[3]);
    (x2 > x1 && y2 > y1).then_some([x1, y1, x2 - x1, y2 - y1])
}

impl Capture for WinCapture {
    fn refresh(&mut self) {
        self.refresh_layout();
    }

    fn displays(&self) -> Vec<DisplayInfo> {
        // Per-monitor DPI aware: points are physical pixels on Windows.
        self.session_monitors()
            .map(|(id, m)| DisplayInfo {
                id,
                width_pt: (m.rect[2] - m.rect[0]) as f64,
                height_pt: (m.rect[3] - m.rect[1]) as f64,
                scale: 1.0,
                origin: [m.rect[0] as f64, m.rect[1] as f64],
            })
            .collect()
    }

    fn display_bounds(&self, display: u32) -> Option<[f64; 4]> {
        // Layout is refreshed by the session (refresh()) before this read
        // each capture cycle; never the startup layout (#748 / #1289).
        let (_, m) = self.session_monitors().find(|(id, _)| *id == display)?;
        Some([
            m.rect[0] as f64,
            m.rect[1] as f64,
            (m.rect[2] - m.rect[0]) as f64,
            (m.rect[3] - m.rect[1]) as f64,
        ])
    }

    fn windows(&self) -> Vec<WindowInfo> {
        self.cycle_windows().into_iter().map(|(_, w)| w).collect()
    }

    fn grab(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let grabbed = self.grab_frame(display, plan);
        if grabbed.is_err() {
            // A failed grab can have used up a stream's new frame without
            // encoding it, so the cached frame may be older than the streams:
            // the next grab builds a fresh one.
            self.last.clear();
        }
        grabbed
    }
}

impl WinCapture {
    fn grab_frame(&mut self, display: u32, plan: &CapturePlan) -> Result<Frame, String> {
        let Some(keep) = &plan.keep else {
            return self.grab_monitor_frame(display, plan);
        };
        // Private mode: only the bound instance's own windows, each from its
        // own capture item. Anything missing fails closed.
        if !matches!(self.grabber, Grabber::Wgc { .. }) {
            return Err("capture: Private mode requires Windows.Graphics.Capture".into());
        }
        let target = self.target.ok_or("capture: Private mode without a bound target")?;
        let windows = self.take_windows();
        let order = winlist::paint_order(&windows, target);
        let start_times = probe::memo_start_time();
        let mut wanted: Vec<(isize, [f64; 4], [f64; 4])> = Vec::new();
        for (hwnd, rect) in order {
            // The app the window belongs to (a Store app frame: the app, not the frame host).
            let (pid, _) = probe::owner_of(probe::hwnd(hwnd));
            if pid != target.pid || start_times(pid) != Some(target.start_time) {
                return Err("capture: a window changed owner".into());
            }
            for k in keep {
                if let Some(part) = intersect(rect, *k) {
                    wanted.push((hwnd, rect, part));
                }
            }
        }
        if wanted.is_empty() {
            return Err("capture: no window of the target app on screen".into());
        }
        // Close streams of windows that are gone; the monitor streams stay.
        let live: Vec<isize> = wanted.iter().map(|(h, _, _)| *h).collect();
        let Self {
            grabber, jpeg, last, ..
        } = self;
        let Grabber::Wgc { d3d, streams, .. } = grabber else {
            return Err("capture: Private mode requires Windows.Graphics.Capture".into());
        };
        streams.retain(|k, _| *k < 0 || live.contains(k));
        // Each window is read once, then its owner is checked again (fresh, not
        // memoized): a Store frame can be handed to another app between the check
        // above and the capture. A window that fails is dropped with every layer
        // it has, and its pixels are never composited. A window that passes keeps
        // its stream's image, which compositing borrows below without cloning.
        let mut checked: HashMap<isize, bool> = HashMap::new();
        let mut layers_meta: Vec<(isize, [f64; 4], [f64; 4])> = Vec::with_capacity(wanted.len());
        let mut skipped_invalid_arg: usize = 0;
        let mut last_invalid_arg: Option<String> = None;
        let mut changed = false;
        for (hwnd, rect, part) in wanted {
            let owned = match checked.get(&hwnd) {
                Some(&owned) => owned,
                None => match Self::window_stream(d3d, streams, hwnd) {
                    Ok((_, win_changed)) => {
                        changed |= win_changed;
                        let (pid, _) = probe::owner_of(probe::hwnd(hwnd));
                        let owned = pid == target.pid && probe::start_time(pid) == Some(target.start_time);
                        if !owned {
                            streams.remove(&hwnd);
                        }
                        checked.insert(hwnd, owned);
                        owned
                    }
                    Err(why) if frame::is_invalid_arg_error(&why) => {
                        // Windows 10 22H2 rejects CreateForWindow with 0x80070057 for
                        // secondary tool windows, owned popups, and IME overlays (#2538).
                        // Skip only those so the target's main window still captures;
                        // if zero target windows succeed, private_capture_error fails closed.
                        streams.remove(&hwnd);
                        checked.insert(hwnd, false);
                        skipped_invalid_arg += 1;
                        last_invalid_arg = Some(frame::annotate_wgc_runtime_error(why, true));
                        false
                    }
                    Err(why) => return Err(frame::annotate_wgc_runtime_error(why, true)),
                },
            };
            if owned {
                layers_meta.push((hwnd, rect, part));
            }
        }
        frame::private_capture_error(layers_meta.len(), skipped_invalid_arg, last_invalid_arg)?;
        let mut effective_mask = plan.mask.clone();
        effective_mask.extend(probe::password_manager_windows_for_pid(target.pid));
        let key = GrabKey::Private {
            target,
            region: plan.region,
            mask: effective_mask.clone(),
            layers: layers_meta.clone(),
        };
        if let Some(frame) = last.reuse(&key, changed) {
            return Ok(frame);
        }
        let layers = layers_meta
            .iter()
            .map(|(hwnd, rect, part)| {
                let image = streams
                    .get(hwnd)
                    .and_then(|s| s.last.as_ref())
                    .ok_or("capture: missing window frame")?;
                Ok(Layer {
                    image,
                    origin: [rect[0], rect[1]],
                    keep: *part,
                })
            })
            .collect::<Result<Vec<Layer>, String>>()?;
        let captured_at = layers_meta
            .iter()
            .filter_map(|(hwnd, _, _)| streams.get(hwnd).and_then(|s| s.captured_at))
            .max();
        let mut img = frame::composite(plan.region, &layers);
        frame::mask(&mut img, plan.region, &effective_mask);
        let frame = encode(jpeg, img, Some(target), captured_at)?;
        last.remember(key, &frame);
        Ok(frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use windows::Win32::Foundation::E_FAIL;

    #[test]
    fn only_access_denied_explains_why_fake_can_still_work() {
        let denied = windows::core::Error::from_hresult(E_ACCESSDENIED);
        let original = denied.message();
        let why = frame::capture_unavailable(Some(1), Err(support_error(denied))).unwrap();
        assert!(why.contains(&original) && why.contains("0x80070005"), "{why}");
        assert!(
            why.contains("--fake") && why.contains("--check-capture") && why.contains("signed-in desktop"),
            "{why}"
        );

        let other = support_error(windows::core::Error::from_hresult(E_FAIL));
        assert!(other.contains("0x80004005") && !other.contains("--fake"), "{other}");
    }

    #[test]
    fn drain_frames_keeps_newest_and_errors_on_closed_pool_or_device_loss() {
        use windows::Win32::Foundation::RO_E_CLOSED;
        use windows::Win32::Graphics::Dxgi::DXGI_ERROR_DEVICE_REMOVED;
        use windows::core::Error;

        let mut frames = [1, 2].into_iter();
        let mut closed = Vec::new();
        let mut next = || frames.next().ok_or_else(Error::empty);
        assert_eq!(drain_frames(&mut next, |f| closed.push(f)).unwrap(), Some(2));
        assert_eq!(drain_frames(next, |f| closed.push(f)).unwrap(), None);
        assert_eq!(closed, [1]);

        let res = drain_frames::<u8>(|| Err(Error::from_hresult(RO_E_CLOSED)), |_| unreachable!());
        assert_eq!(res.unwrap_err().code(), RO_E_CLOSED);

        let mut dev_frames = [Ok(1), Ok(2), Err(Error::from_hresult(DXGI_ERROR_DEVICE_REMOVED))].into_iter();
        let mut dev_closed = Vec::new();
        let dev_res = drain_frames(|| dev_frames.next().unwrap(), |f| dev_closed.push(f));
        assert_eq!(dev_res.unwrap_err().code(), DXGI_ERROR_DEVICE_REMOVED);
        assert_eq!(dev_closed, [1, 2]);
    }
}
