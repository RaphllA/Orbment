use crate::{CapturedImage, Point, PrivacyApply, PrivacyNotice, PrivacySession, Rect};
use crate::{
    arrow_comment::{ArrowComment, ArrowCommentEditor, EditResult, placement},
    canvas_mark::{
        Mark, MarkKind, MarkStyle, MosaicMode, MosaicSettings, Scene, arrow_head_points,
        draw_mark_preview_bgra, draw_mark_preview_with_overlays_bgra, draw_overlay_marks_bgra,
        mark_label_bgra, render_ui_text, resize_rect_by_handle, resolve_mark,
    },
};
use anyhow::{Context, Result, anyhow, ensure};
use orbment_ui::D2dContext;
use std::{
    cell::RefCell,
    collections::{HashMap, HashSet},
    mem::size_of,
    rc::Rc,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
    thread,
    time::{Duration, Instant},
};
use windows::{
    Foundation::TypedEventHandler,
    Graphics::{
        Capture::*,
        DirectX::{Direct3D11::IDirect3DDevice, DirectXPixelFormat},
    },
    Win32::{
        Foundation::*,
        Graphics::{
            Direct3D::*,
            Direct3D11::*,
            Dwm::*,
            Dxgi::{Common::*, *},
            Gdi::*,
        },
        System::{
            Com::*,
            LibraryLoader::GetModuleHandleW,
            Registry::*,
            WinRT::{
                Direct3D11::*, Graphics::Capture::IGraphicsCaptureItemInterop,
                RO_INIT_MULTITHREADED, RoGetActivationFactory, RoInitialize, RoUninitialize,
            },
        },
        UI::{
            Accessibility::*, Controls::WM_MOUSELEAVE, HiDpi::*, Input::KeyboardAndMouse::*,
            WindowsAndMessaging::*,
        },
    },
    core::{BOOL, HSTRING, Interface, PCWSTR, PWSTR, RuntimeName, w},
};

pub(crate) const FRAME_MESSAGE: u32 = WM_APP + 161;
const PROBE_MESSAGE: u32 = WM_APP + 162;
const PRIVACY_READY_MESSAGE: u32 = WM_APP + 164;
const PRIVACY_NOTICE_TIMER_ID: usize = 2;

pub(crate) fn wide(value: &str) -> Vec<u16> {
    value.encode_utf16().chain(Some(0)).collect()
}
fn rectangle(r: RECT) -> Rect {
    Rect {
        x: r.left as f64,
        y: r.top as f64,
        width: (r.right - r.left) as f64,
        height: (r.bottom - r.top) as f64,
    }
}

#[derive(Clone, Debug)]
pub struct Monitor {
    pub handle: isize,
    pub bounds: Rect,
    pub dpi: u32,
    pub name: String,
    pub hdr: bool,
}

pub fn monitors() -> Result<Vec<Monitor>> {
    unsafe extern "system" fn collect(
        monitor: HMONITOR,
        _: HDC,
        _: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        unsafe {
            let list = &mut *(data.0 as *mut Vec<Monitor>);
            let mut info = MONITORINFOEXW::default();
            info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
            if GetMonitorInfoW(monitor, &mut info as *mut _ as *mut MONITORINFO).as_bool() {
                let mut x = 96;
                let mut y = 96;
                let _ = GetDpiForMonitor(monitor, MDT_EFFECTIVE_DPI, &mut x, &mut y);
                let name = String::from_utf16_lossy(
                    &info.szDevice[..info
                        .szDevice
                        .iter()
                        .position(|c| *c == 0)
                        .unwrap_or(info.szDevice.len())],
                );
                list.push(Monitor {
                    handle: monitor.0 as isize,
                    bounds: rectangle(info.monitorInfo.rcMonitor),
                    dpi: x,
                    name,
                    hdr: false,
                });
            }
            TRUE
        }
    }
    let mut list: Vec<Monitor> = Vec::new();
    unsafe {
        EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut list as *mut _ as isize),
        )
        .ok()?;
    }
    ensure!(!list.is_empty(), "No desktop monitors");
    for monitor in &mut list {
        monitor.hdr = monitor_hdr(monitor);
    }
    Ok(list)
}

fn monitor_hdr(monitor: &Monitor) -> bool {
    unsafe {
        if let Ok(factory) = CreateDXGIFactory1::<IDXGIFactory1>() {
            let mut ai = 0;
            while let Ok(adapter) = factory.EnumAdapters1(ai) {
                let mut oi = 0;
                while let Ok(output) = adapter.EnumOutputs(oi) {
                    if let Ok(desc) = output.GetDesc()
                        && desc.Monitor.0 as isize == monitor.handle
                        && let Ok(output6) = output.cast::<IDXGIOutput6>()
                        && let Ok(desc) = output6.GetDesc1()
                    {
                        return desc.ColorSpace == DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020;
                    }
                    oi += 1;
                }
                ai += 1;
            }
        }
        // On older output interfaces consult only the matching monitor's persisted HDR switch.
        let mut device = DISPLAY_DEVICEW {
            cb: size_of::<DISPLAY_DEVICEW>() as u32,
            ..Default::default()
        };
        let name = wide(&monitor.name);
        if !EnumDisplayDevicesW(
            PCWSTR(name.as_ptr()),
            0,
            &mut device,
            EDD_GET_DEVICE_INTERFACE_NAME,
        )
        .as_bool()
        {
            return false;
        }
        let id = String::from_utf16_lossy(&device.DeviceID).to_ascii_lowercase();
        let model = id.split('#').nth(1).unwrap_or("");
        if model.is_empty() {
            return false;
        }
        let mut key = HKEY::default();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            w!("SYSTEM\\CurrentControlSet\\Control\\GraphicsDrivers\\MonitorDataStore"),
            Some(0),
            KEY_READ,
            &mut key,
        )
        .is_err()
        {
            return false;
        }
        let mut result = false;
        for index in 0..4096 {
            let mut text = [0u16; 512];
            let mut len = text.len() as u32;
            let status = RegEnumKeyExW(
                key,
                index,
                Some(PWSTR(text.as_mut_ptr())),
                &mut len,
                None,
                None,
                None,
                None,
            );
            if status != ERROR_SUCCESS {
                break;
            }
            let sub = String::from_utf16_lossy(&text[..len as usize]);
            if sub.to_ascii_lowercase().contains(model) {
                let mut value = 0u32;
                let mut bytes = 4;
                if RegGetValueW(
                    key,
                    PCWSTR(text.as_ptr()),
                    w!("HDREnabled"),
                    RRF_RT_REG_DWORD,
                    None,
                    Some(&mut value as *mut _ as *mut _),
                    Some(&mut bytes),
                ) == ERROR_SUCCESS
                    && value != 0
                {
                    result = true;
                    break;
                }
            }
        }
        let _ = RegCloseKey(key);
        result
    }
}

pub fn virtual_desktop() -> Rect {
    unsafe {
        Rect {
            x: GetSystemMetrics(SM_XVIRTUALSCREEN) as f64,
            y: GetSystemMetrics(SM_YVIRTUALSCREEN) as f64,
            width: GetSystemMetrics(SM_CXVIRTUALSCREEN) as f64,
            height: GetSystemMetrics(SM_CYVIRTUALSCREEN) as f64,
        }
    }
}
pub fn menu_active() -> bool {
    unsafe {
        let mut info = GUITHREADINFO {
            cbSize: size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        GetGUIThreadInfo(0, &mut info).is_ok() && info.flags.0 & 0x1c != 0
    }
}

#[derive(Clone, Debug)]
pub enum CaptureSource {
    Desktop(Rect),
    Window { hwnd: isize, roi: Option<Rect> },
}

struct Apartment;
impl Apartment {
    fn new() -> Result<Self> {
        unsafe {
            RoInitialize(RO_INIT_MULTITHREADED)?;
        }
        Ok(Self)
    }
}
impl Drop for Apartment {
    fn drop(&mut self) {
        unsafe {
            RoUninitialize();
        }
    }
}

struct WgcCapture {
    device: ID3D11Device,
    context: ID3D11DeviceContext,
    pool: Direct3D11CaptureFramePool,
    session: GraphicsCaptureSession,
    item: GraphicsCaptureItem,
    include_cursor: bool,
    started: bool,
    winrt: IDirect3DDevice,
    event: i64,
    arrived: mpsc::Receiver<()>,
    staging: [Option<ID3D11Texture2D>; 3],
    readback_box: Option<D3D11_BOX>,
    timestamps: [i64; 3],
    slot: usize,
    filled: usize,
    size: [u32; 2],
    hdr: bool,
    last_frame: Option<(i64, Arc<CapturedImage>)>,
}
impl WgcCapture {
    fn new(hwnd: Option<isize>, monitor: &Monitor, include_cursor: bool) -> Result<Self> {
        unsafe {
            // Generated static methods cache factories beyond this worker's MTA lifetime.
            // Activate locally so restarting capture cannot reuse a torn-down factory.
            let support: IGraphicsCaptureSessionStatics =
                RoGetActivationFactory(&HSTRING::from(GraphicsCaptureSession::NAME))?;
            let mut supported = false;
            (support.vtable().IsSupported)(support.as_raw(), &mut supported).ok()?;
            ensure!(supported, "Windows Graphics Capture unavailable");
            let mut device = None;
            let mut context = None;
            D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                None,
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            )?;
            let device = device.context("D3D11 capture device missing")?;
            let context = context.context("D3D11 immediate context missing")?;
            let dxgi: IDXGIDevice = device.cast()?;
            let winrt: IDirect3DDevice = CreateDirect3D11DeviceFromDXGIDevice(&dxgi)?.cast()?;
            let interop: IGraphicsCaptureItemInterop =
                RoGetActivationFactory(&HSTRING::from(GraphicsCaptureItem::NAME))?;
            let item: GraphicsCaptureItem = if let Some(hwnd) = hwnd {
                interop.CreateForWindow(HWND(hwnd as *mut _))?
            } else {
                interop.CreateForMonitor(HMONITOR(monitor.handle as *mut _))?
            };
            let size = item.Size()?;
            ensure!(
                size.Width > 0 && size.Height > 0,
                "Capture source minimized or closed"
            );
            let format = if monitor.hdr {
                DirectXPixelFormat::R16G16B16A16Float
            } else {
                DirectXPixelFormat::B8G8R8A8UIntNormalized
            };
            let factory: IDirect3D11CaptureFramePoolStatics2 =
                RoGetActivationFactory(&HSTRING::from(Direct3D11CaptureFramePool::NAME))?;
            let mut raw_pool = std::ptr::null_mut();
            (factory.vtable().CreateFreeThreaded)(
                factory.as_raw(),
                winrt.as_raw(),
                format,
                3,
                size,
                &mut raw_pool,
            )
            .ok()?;
            let pool: Direct3D11CaptureFramePool = windows::core::Type::from_abi(raw_pool)?;
            let (tx, arrived) = mpsc::sync_channel(1);
            let event = pool.FrameArrived(&TypedEventHandler::new(move |_, _| {
                let _ = tx.try_send(());
                Ok(())
            }))?;
            let session = create_capture_session(&pool, &item, include_cursor)?;
            Ok(Self {
                device,
                context,
                pool,
                session,
                item,
                include_cursor,
                started: false,
                winrt,
                event,
                arrived,
                staging: [None, None, None],
                readback_box: None,
                timestamps: [0; 3],
                slot: 0,
                filled: 0,
                size: [size.Width as u32, size.Height as u32],
                hdr: monitor.hdr,
                last_frame: None,
            })
        }
    }
    fn try_frame(&self) -> Result<Option<Direct3D11CaptureFrame>> {
        unsafe {
            let mut raw = std::ptr::null_mut();
            (self.pool.vtable().TryGetNextFrame)(self.pool.as_raw(), &mut raw).ok()?;
            // An empty frame pool returns S_OK with a null interface.
            Ok((!raw.is_null()).then(|| Direct3D11CaptureFrame::from_raw(raw)))
        }
    }
    fn next_fresh(&mut self) -> Result<(i64, Arc<CapturedImage>)> {
        let restart = self.started;
        if restart {
            self.session.Close()?;
            self.started = false;
        }
        while self.arrived.try_recv().is_ok() {}
        let frame = drain_then_capture(
            self,
            |capture| capture.try_frame(),
            |frame| frame.Close().map_err(Into::into),
            |capture| {
                if restart {
                    capture.session = create_capture_session(
                        &capture.pool,
                        &capture.item,
                        capture.include_cursor,
                    )?;
                }
                capture.last_frame = None;
                capture.staging = [None, None, None];
                capture.filled = 0;
                capture.start()
            },
            |capture| capture.next(Duration::from_secs(3)),
        );
        self.last_frame = None;
        frame
    }
    fn start(&mut self) -> Result<()> {
        if !self.started {
            self.session.StartCapture()?;
            self.started = true;
        }
        Ok(())
    }
    fn next(&mut self, timeout: Duration) -> Result<(i64, Arc<CapturedImage>)> {
        self.start()?;
        let deadline = Instant::now() + timeout;
        let frame = loop {
            if let Some(frame) = self.try_frame()? {
                break frame;
            }
            match self
                .arrived
                .recv_timeout(deadline.saturating_duration_since(Instant::now()))
            {
                Ok(()) => {}
                Err(mpsc::RecvTimeoutError::Timeout) if self.last_frame.is_some() => {
                    let latest = (self.slot + 2) % 3;
                    if self.staging[latest].is_some()
                        && self.timestamps[latest] > self.last_frame.as_ref().unwrap().0
                    {
                        self.last_frame = Some(self.read_staging(latest, self.size)?);
                    }
                    let (captured_at, image) = self.last_frame.as_ref().unwrap();
                    return Ok((*captured_at, Arc::clone(image)));
                }
                Err(error) => return Err(error).context("WGC frame deadline elapsed"),
            }
        };
        let size = frame.ContentSize()?;
        let timestamp = frame.SystemRelativeTime()?.Duration;
        let result = (|| unsafe {
            ensure!(
                size.Width > 0 && size.Height > 0,
                "Capture source minimized or closed"
            );
            let access: IDirect3DDxgiInterfaceAccess = frame.Surface()?.cast()?;
            let source: ID3D11Texture2D = access.GetInterface()?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            source.GetDesc(&mut desc);
            if self.size != [size.Width as u32, size.Height as u32]
                || desc.Width != self.size[0]
                || desc.Height != self.size[1]
            {
                self.staging = [None, None, None];
                self.filled = 0;
            }
            let (width, height) = if let Some(area) = &self.readback_box {
                ensure!(
                    area.right <= desc.Width.min(size.Width as u32)
                        && area.bottom <= desc.Height.min(size.Height as u32),
                    "Long screenshot outside capture texture"
                );
                (area.right - area.left, area.bottom - area.top)
            } else {
                (desc.Width, desc.Height)
            };
            let slot = self.slot;
            self.slot = (slot + 1) % 3;
            if self.staging[slot].is_none() {
                let staging_desc = D3D11_TEXTURE2D_DESC {
                    Width: width,
                    Height: height,
                    Usage: D3D11_USAGE_STAGING,
                    BindFlags: 0,
                    CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                    MiscFlags: 0,
                    ..desc
                };
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut self.staging[slot]))?;
            }
            let dst = self.staging[slot].as_ref().unwrap();
            if let Some(area) = &self.readback_box {
                self.context
                    .CopySubresourceRegion(dst, 0, 0, 0, 0, &source, 0, Some(area));
            } else {
                self.context.CopyResource(dst, &source);
            }
            self.timestamps[slot] = timestamp;
            self.filled = (self.filled + 1).min(3);
            // After warm-up read the oldest completed slot while the GPU fills the current one.
            let read_slot = (slot + 4 - self.filled) % 3;
            if let Some((prev_ts, prev_image)) = &self.last_frame
                && self.timestamps[read_slot] <= *prev_ts
            {
                return Ok((*prev_ts, Arc::clone(prev_image)));
            }
            self.read_staging(read_slot, [size.Width as u32, size.Height as u32])
        })();
        let _ = frame.Close();
        // Recreate only after the frame/surface references have been returned to the pool.
        if size.Width > 0 && size.Height > 0 && self.size != [size.Width as u32, size.Height as u32]
        {
            let format = if self.hdr {
                DirectXPixelFormat::R16G16B16A16Float
            } else {
                DirectXPixelFormat::B8G8R8A8UIntNormalized
            };
            self.pool.Recreate(&self.winrt, format, 3, size)?;
            self.size = [size.Width as u32, size.Height as u32];
            self.staging = [None, None, None];
            self.filled = 0;
        }
        if let Ok((captured_at, image)) = &result {
            self.last_frame = Some((*captured_at, Arc::clone(image)));
        }
        result
    }
    fn read_staging(
        &self,
        slot: usize,
        content_size: [u32; 2],
    ) -> Result<(i64, Arc<CapturedImage>)> {
        unsafe {
            let target = self.staging[slot]
                .as_ref()
                .context("Capture staging slot is empty")?;
            let mut desc = D3D11_TEXTURE2D_DESC::default();
            target.GetDesc(&mut desc);
            let width = desc.Width.min(content_size[0]);
            let height = desc.Height.min(content_size[1]);
            ensure!(
                width > 0 && height > 0,
                "Invalid capture staging dimensions"
            );
            let byte_len = (width as usize)
                .checked_mul(height as usize)
                .and_then(|v| v.checked_mul(4))
                .context("Capture staging buffer size overflow")?;
            let mut pixels = Vec::new();
            pixels
                .try_reserve_exact(byte_len)
                .context("WGC readback buffer")?;
            pixels.resize(byte_len, 0u8);
            let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
            map_staging_read(|flags| {
                self.context
                    .Map(target, 0, D3D11_MAP_READ, flags, Some(&mut mapped))
            })?;
            let row_bytes = width as usize * if self.hdr { 8 } else { 4 };
            if mapped.pData.is_null() || (mapped.RowPitch as usize) < row_bytes {
                self.context.Unmap(target, 0);
                return Err(anyhow!("Invalid capture staging buffer or row pitch"));
            }
            for y in 0..height as usize {
                let row = (mapped.pData as *const u8).add(y * mapped.RowPitch as usize);
                let dst = &mut pixels[y * width as usize * 4..(y + 1) * width as usize * 4];
                if self.hdr {
                    for (x, pixel) in dst.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                        let channels = std::slice::from_raw_parts(row.add(x * 8), 8);
                        let linear = |i: usize| {
                            half_to_float(u16::from_le_bytes([
                                channels[i * 2],
                                channels[i * 2 + 1],
                            ]))
                        };
                        let mapped = tone_map([linear(0), linear(1), linear(2)]);
                        pixel.copy_from_slice(&[mapped[2], mapped[1], mapped[0], 255]);
                    }
                } else {
                    dst.copy_from_slice(std::slice::from_raw_parts(row, dst.len()));
                    for p in dst.as_chunks_mut::<4>().0 {
                        p[3] = 255;
                    }
                }
            }
            self.context.Unmap(target, 0);
            Ok((
                self.timestamps[slot],
                Arc::new(CapturedImage {
                    width,
                    height,
                    pixels,
                }),
            ))
        }
    }
}
impl Drop for WgcCapture {
    fn drop(&mut self) {
        let _ = self.pool.RemoveFrameArrived(self.event);
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

fn create_capture_session(
    pool: &Direct3D11CaptureFramePool,
    item: &GraphicsCaptureItem,
    include_cursor: bool,
) -> Result<GraphicsCaptureSession> {
    let session = pool.CreateCaptureSession(item)?;
    if session.cast::<IGraphicsCaptureSession3>().is_ok() {
        let _ = session.SetIsBorderRequired(false);
    }
    session.SetIsCursorCaptureEnabled(include_cursor)?;
    Ok(session)
}

fn drain_then_capture<State, Frame, Output>(
    state: &mut State,
    mut take: impl FnMut(&mut State) -> Result<Option<Frame>>,
    mut release: impl FnMut(Frame) -> Result<()>,
    start: impl FnOnce(&mut State) -> Result<()>,
    capture: impl FnOnce(&mut State) -> Result<Output>,
) -> Result<Output> {
    while let Some(frame) = take(state)? {
        release(frame)?;
    }
    start(state)?;
    capture(state)
}

fn map_staging_read(
    mut map: impl FnMut(u32) -> windows::core::Result<()>,
) -> windows::core::Result<()> {
    match map(D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32) {
        Err(error) if error.code() == DXGI_ERROR_WAS_STILL_DRAWING => map(0),
        result => result,
    }
}

fn half_to_float(bits: u16) -> f32 {
    let sign = if bits & 0x8000 != 0 { -1.0 } else { 1.0 };
    let exp = (bits >> 10) & 31;
    let fraction = (bits & 1023) as f32;
    match exp {
        0 => sign * fraction * 2.0f32.powi(-24),
        31 => {
            if fraction == 0.0 {
                sign * 65504.0
            } else {
                0.0
            }
        }
        _ => sign * (1.0 + fraction / 1024.0) * 2.0f32.powi(exp as i32 - 15),
    }
}
fn tone_map(rgb: [f32; 3]) -> [u8; 3] {
    let luminance = (rgb[0] * 0.2126 + rgb[1] * 0.7152 + rgb[2] * 0.0722).max(0.0);
    let factor = 1.0 / (1.0 + luminance / 4.0);
    rgb.map(|v| {
        let v = (v.max(0.0) * factor).min(1.0);
        let s = if v <= 0.0031308 {
            v * 12.92
        } else {
            1.055 * v.powf(1.0 / 2.4) - 0.055
        };
        (s * 255.0).round() as u8
    })
}

pub(crate) struct Dib {
    pub dc: HDC,
    pub bitmap: HBITMAP,
    old: HGDIOBJ,
    pub bits: *mut u8,
    pub width: u32,
    pub height: u32,
}
impl Dib {
    pub(crate) fn present_layered(&self, hwnd: HWND) -> Result<()> {
        let size = SIZE {
            cx: self.width as i32,
            cy: self.height as i32,
        };
        unsafe {
            UpdateLayeredWindow(
                hwnd,
                None,
                None,
                Some(&size),
                Some(self.dc),
                Some(&POINT::default()),
                COLORREF(0),
                Some(&BLENDFUNCTION {
                    BlendOp: AC_SRC_OVER as u8,
                    BlendFlags: 0,
                    SourceConstantAlpha: 255,
                    AlphaFormat: AC_SRC_ALPHA as u8,
                }),
                ULW_ALPHA,
            )
            .context("UpdateLayeredWindow")?;
        }
        Ok(())
    }
    pub fn new(width: u32, height: u32) -> Result<Self> {
        unsafe {
            let dc = CreateCompatibleDC(None);
            ensure!(!dc.is_invalid(), "CreateCompatibleDC failed");
            let info = BITMAPINFO {
                bmiHeader: BITMAPINFOHEADER {
                    biSize: size_of::<BITMAPINFOHEADER>() as u32,
                    biWidth: width as i32,
                    biHeight: -(height as i32),
                    biPlanes: 1,
                    biBitCount: 32,
                    biCompression: BI_RGB.0,
                    ..Default::default()
                },
                ..Default::default()
            };
            let mut bits = std::ptr::null_mut();
            let bitmap = match CreateDIBSection(Some(dc), &info, DIB_RGB_COLORS, &mut bits, None, 0)
            {
                Ok(v) => v,
                Err(e) => {
                    let _ = DeleteDC(dc);
                    return Err(e).context("CreateDIBSection");
                }
            };
            let old = SelectObject(dc, HGDIOBJ(bitmap.0));
            Ok(Self {
                dc,
                bitmap,
                old,
                bits: bits.cast(),
                width,
                height,
            })
        }
    }
    pub fn image(&self) -> CapturedImage {
        CapturedImage {
            width: self.width,
            height: self.height,
            pixels: unsafe {
                std::slice::from_raw_parts(
                    self.bits,
                    self.width as usize * self.height as usize * 4,
                )
            }
            .to_vec(),
        }
    }
}
impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(HGDIOBJ(self.bitmap.0));
            let _ = DeleteDC(self.dc);
        }
    }
}

fn qpc_100ns() -> Result<i64> {
    let mut ticks = 0;
    let mut frequency = 0;
    unsafe {
        windows::Win32::System::Performance::QueryPerformanceCounter(&mut ticks)?;
        windows::Win32::System::Performance::QueryPerformanceFrequency(&mut frequency)?;
    }
    ensure!(frequency > 0, "Invalid QPC frequency");
    Ok((ticks as i128 * 10_000_000 / frequency as i128) as i64)
}
fn bitblt_timed(rect: Rect) -> Result<(i64, CapturedImage)> {
    rect.validate()?;
    let dib = Dib::new(rect.width as u32, rect.height as u32)?;
    let start = qpc_100ns()?;
    unsafe {
        let screen = GetDC(None);
        ensure!(!screen.is_invalid(), "Desktop DC unavailable");
        let result = BitBlt(
            dib.dc,
            0,
            0,
            dib.width as i32,
            dib.height as i32,
            Some(screen),
            rect.x as i32,
            rect.y as i32,
            SRCCOPY | CAPTUREBLT,
        );
        ReleaseDC(None, screen);
        result?;
    }
    let timestamp = start + (qpc_100ns()? - start) / 2;
    let mut image = dib.image();
    for p in image.pixels.as_chunks_mut::<4>().0 {
        p[3] = 255;
    }
    Ok((timestamp, image))
}

struct CapturePipeline {
    source: CaptureSource,
    entries: Vec<(Monitor, Option<WgcCapture>)>,
}
// The WGC source is the entire monitor. Only stage the selected pixels for
// single-monitor long shots. Composited and fractional selections keep the
// existing desktop path. Coordinates here are physical monitor-relative pixels.
fn longshot_box(region: Rect, monitor: Rect) -> Option<D3D11_BOX> {
    if region.intersection(monitor) != Some(region)
        || [region.x, region.y, region.width, region.height]
            .iter()
            .any(|v| v.fract() != 0.)
    {
        return None;
    }
    let left = (region.x - monitor.x) as u32;
    let top = (region.y - monitor.y) as u32;
    Some(D3D11_BOX {
        left,
        top,
        front: 0,
        right: left + region.width as u32,
        bottom: top + region.height as u32,
        back: 1,
    })
}

impl CapturePipeline {
    fn restrict_longshot_readback(&mut self) {
        if let CaptureSource::Desktop(region) = self.source
            && let [(monitor, capture)] = self.entries.as_mut_slice()
            && let Some(area) = longshot_box(region, monitor.bounds)
        {
            if let Some(wgc) = capture {
                wgc.readback_box = Some(area);
            }
            // Both WGC and the existing BitBlt fallback now return this exact extent.
            monitor.bounds = region;
        }
    }
    fn new(source: CaptureSource, include_cursor: bool) -> Result<Self> {
        if let CaptureSource::Desktop(rect) = &source {
            rect.validate()?;
        }
        let all = monitors()?;
        let selected = match &source {
            CaptureSource::Desktop(rect) => all
                .into_iter()
                .filter(|m| m.bounds.intersection(*rect).is_some())
                .collect::<Vec<_>>(),
            CaptureSource::Window { hwnd, .. } => {
                let monitor =
                    unsafe { MonitorFromWindow(HWND(*hwnd as *mut _), MONITOR_DEFAULTTONEAREST) };
                all.into_iter()
                    .filter(|m| m.handle == monitor.0 as isize)
                    .collect()
            }
        };
        ensure!(
            !selected.is_empty(),
            "Capture region is outside the desktop"
        );
        let hwnd = match source {
            CaptureSource::Window { hwnd, .. } => Some(hwnd),
            _ => None,
        };
        let entries = selected
            .into_iter()
            .map(|m| {
                let capture = match WgcCapture::new(hwnd, &m, include_cursor) {
                    Ok(v) => Some(v),
                    Err(e) => {
                        tracing::debug!(error=%e,"WGC unavailable; using desktop BitBlt");
                        None
                    }
                };
                (m, capture)
            })
            .collect();
        Ok(Self { source, entries })
    }
    fn next(&mut self) -> Result<CapturedImage> {
        self.next_frame(true).map(|(_, image)| image)
    }
    fn next_timed(&mut self) -> Result<(i64, CapturedImage)> {
        self.next_frame(false)
    }
    fn next_frame(&mut self, fresh: bool) -> Result<(i64, CapturedImage)> {
        let (bounds, is_window) = match self.source {
            CaptureSource::Desktop(rect) => (rect, false),
            CaptureSource::Window { hwnd, .. } => {
                let mut r = RECT::default();
                unsafe {
                    GetWindowRect(HWND(hwnd as *mut _), &mut r)?;
                }
                (rectangle(r).validate()?, true)
            }
        };
        let target_width = bounds.width as u32;
        let target_height = bounds.height as u32;
        let single_entry = self.entries.len() == 1;
        let mut output: Option<CapturedImage> = None;
        let mut timestamp = 0;
        for (monitor, capture) in &mut self.entries {
            let source_bounds = if is_window { bounds } else { monitor.bounds };
            let (captured_at, frame) = if let Some(wgc) = capture {
                let frame = if fresh {
                    wgc.next_fresh()
                } else {
                    let timeout = if wgc.last_frame.is_some() {
                        Duration::ZERO
                    } else {
                        Duration::from_millis(750)
                    };
                    wgc.next(timeout)
                };
                match frame {
                    Ok(frame) => frame,
                    Err(e) => {
                        tracing::debug!(error=%e,"WGC readback failed; using BitBlt");
                        *capture = None;
                        let (captured_at, image) =
                            bitblt_timed(source_bounds).context("BitBlt desktop readback")?;
                        (captured_at, Arc::new(image))
                    }
                }
            } else {
                let (captured_at, image) =
                    bitblt_timed(source_bounds).context("BitBlt desktop readback")?;
                (captured_at, Arc::new(image))
            };
            // A composed desktop frame is dated by its newest contributing monitor.
            timestamp = timestamp.max(captured_at);
            if is_window {
                let image = match self.source {
                    CaptureSource::Window { roi: Some(roi), .. } => frame.crop(roi)?,
                    _ => Arc::unwrap_or_clone(frame),
                };
                return Ok((captured_at, image));
            }
            if single_entry
                && source_bounds == bounds
                && frame.width == target_width
                && frame.height == target_height
            {
                return Ok((captured_at, Arc::unwrap_or_clone(frame)));
            }
            if let Some(region) = source_bounds.intersection(bounds) {
                let output = output.get_or_insert_with(|| CapturedImage {
                    width: target_width,
                    height: target_height,
                    pixels: vec![0; target_width as usize * target_height as usize * 4],
                });
                let x = (region.x - source_bounds.x) as usize;
                let y = (region.y - source_bounds.y) as usize;
                let dst_x = (region.x - bounds.x) as usize;
                let dst_y = (region.y - bounds.y) as usize;
                let count = region.width as usize * 4;
                for row in 0..region.height as usize {
                    let src = ((y + row) * frame.width as usize + x) * 4;
                    let dst = ((dst_y + row) * output.width as usize + dst_x) * 4;
                    if src + count <= frame.pixels.len() && dst + count <= output.pixels.len() {
                        output.pixels[dst..dst + count]
                            .copy_from_slice(&frame.pixels[src..src + count]);
                    }
                }
            }
        }
        let output = output.unwrap_or_else(|| CapturedImage {
            width: target_width,
            height: target_height,
            pixels: vec![0; target_width as usize * target_height as usize * 4],
        });
        Ok((timestamp, output))
    }
}

pub fn capture_rect(rect: Rect) -> Result<CapturedImage> {
    capture_source(CaptureSource::Desktop(rect))
}

struct RecorderWake {
    thread: thread::Thread,
    paused: Arc<AtomicBool>,
}

pub(crate) struct StreamPublisher {
    frame: Arc<Mutex<Option<(i64, CapturedImage)>>>,
    changed: Arc<AtomicBool>,
    error: Arc<Mutex<Option<String>>>,
    wake: Arc<Mutex<Option<isize>>>,
    recorder_wake: Option<RecorderWake>,
}
impl StreamPublisher {
    pub(crate) fn publish_frame(&self, image: (i64, CapturedImage)) {
        *self.frame.lock().unwrap() = Some(image);
        self.changed.store(true, Ordering::Release);
        if let Some(recorder) = &self.recorder_wake
            && !recorder.paused.load(Ordering::Acquire)
        {
            recorder.thread.unpark();
        }
        self.post_window_wake();
    }
    pub(crate) fn publish_error(&self, message: String) {
        *self.error.lock().unwrap() = Some(message);
        if let Some(recorder) = &self.recorder_wake {
            recorder.thread.unpark();
        }
        self.post_window_wake();
    }
    fn post_window_wake(&self) {
        if let Some(hwnd) = *self.wake.lock().unwrap() {
            unsafe {
                let _ = PostMessageW(
                    Some(HWND(hwnd as *mut _)),
                    FRAME_MESSAGE,
                    WPARAM(0),
                    LPARAM(0),
                );
            }
        }
    }
}

/// The worker owns its capture device. Only CPU bytes cross to the UI device.
pub struct CaptureStream {
    frame: Arc<Mutex<Option<(i64, CapturedImage)>>>,
    changed: Arc<AtomicBool>,
    stop: Arc<AtomicBool>,
    worker: Option<thread::JoinHandle<()>>,
    error: Arc<Mutex<Option<String>>>,
    wake: Arc<Mutex<Option<isize>>>,
}
impl CaptureStream {
    pub fn start(source: CaptureSource) -> Result<Self> {
        Self::start_with_fps(source, 30)
    }
    pub fn start_with_fps(source: CaptureSource, fps: u32) -> Result<Self> {
        Self::start_with_options(source, fps, false)
    }
    pub fn start_with_options(
        source: CaptureSource,
        fps: u32,
        include_cursor: bool,
    ) -> Result<Self> {
        Self::start_inner(source, fps, include_cursor, None, false)
    }
    pub(crate) fn start_for_longshot(region: Rect, fps: u32) -> Result<Self> {
        Self::start_inner(CaptureSource::Desktop(region), fps, false, None, true)
    }
    pub(crate) fn start_for_recorder(
        source: CaptureSource,
        fps: u32,
        include_cursor: bool,
        wake_thread: thread::Thread,
        paused: Arc<AtomicBool>,
    ) -> Result<Self> {
        Self::start_inner(
            source,
            fps,
            include_cursor,
            Some(RecorderWake {
                thread: wake_thread,
                paused,
            }),
            false,
        )
    }
    fn start_inner(
        source: CaptureSource,
        fps: u32,
        include_cursor: bool,
        recorder_wake: Option<RecorderWake>,
        longshot: bool,
    ) -> Result<Self> {
        ensure!(
            (1..=240).contains(&fps),
            "Capture frame rate must be 1–240 FPS"
        );
        let interval = Duration::from_secs_f64(1.0 / fps as f64);
        let frame = Arc::new(Mutex::new(None));
        let changed = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let wake = Arc::new(Mutex::new(None));
        let stop_flag = stop.clone();
        let publisher = StreamPublisher {
            frame: frame.clone(),
            changed: changed.clone(),
            error: error.clone(),
            wake: wake.clone(),
            recorder_wake,
        };
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let worker = thread::Builder::new()
            .name("orbment-window-capture".into())
            .spawn(move || {
                let setup = (|| {
                    let apartment = Apartment::new()?;
                    let mut pipeline = CapturePipeline::new(source, include_cursor)?;
                    if longshot {
                        pipeline.restrict_longshot_readback();
                    }
                    Ok::<_, anyhow::Error>((apartment, pipeline))
                })();
                let (_apartment, mut pipeline) = match setup {
                    Ok(v) => {
                        let _ = ready_tx.send(Ok(()));
                        v
                    }
                    Err(err) => {
                        let _ = ready_tx.send(Err(format!("{err:#}")));
                        return;
                    }
                };
                while !stop_flag.load(Ordering::Acquire) {
                    let start = Instant::now();
                    match pipeline.next_timed() {
                        Ok(image) => publisher.publish_frame(image),
                        Err(err) => {
                            publisher.publish_error(format!("{err:#}"));
                            break;
                        }
                    }
                    if let Some(delay) = interval.checked_sub(start.elapsed()) {
                        thread::sleep(delay);
                    }
                }
            })?;
        ready_rx
            .recv()
            .context("Capture worker disconnected")?
            .map_err(|e| anyhow!(e))?;
        Ok(Self {
            frame,
            changed,
            stop,
            worker: Some(worker),
            error,
            wake,
        })
    }
    #[cfg(test)]
    pub(crate) fn synthetic_for_recorder(
        wake_thread: thread::Thread,
        paused: Arc<AtomicBool>,
    ) -> (Self, StreamPublisher) {
        let frame = Arc::new(Mutex::new(None));
        let changed = Arc::new(AtomicBool::new(false));
        let stop = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let wake = Arc::new(Mutex::new(None));
        let publisher = StreamPublisher {
            frame: frame.clone(),
            changed: changed.clone(),
            error: error.clone(),
            wake: wake.clone(),
            recorder_wake: Some(RecorderWake {
                thread: wake_thread,
                paused,
            }),
        };
        let stream = Self {
            frame,
            changed,
            stop,
            worker: None,
            error,
            wake,
        };
        (stream, publisher)
    }
    pub fn latest(&self) -> Option<CapturedImage> {
        self.latest_timed().map(|(_, image)| image)
    }
    /// Absolute source QPC time in 100ns units, retained through readback and worker delivery.
    pub fn latest_timed(&self) -> Option<(i64, CapturedImage)> {
        if self.changed.swap(false, Ordering::AcqRel) {
            self.frame.lock().unwrap().take()
        } else {
            None
        }
    }
    pub fn take_error(&self) -> Option<String> {
        self.error.lock().unwrap().take()
    }
    pub fn set_wake_window(&self, hwnd: HWND) {
        *self.wake.lock().unwrap() = Some(hwnd.0 as isize);
        unsafe {
            let _ = PostMessageW(Some(hwnd), FRAME_MESSAGE, WPARAM(0), LPARAM(0));
        }
    }
}
impl Drop for CaptureStream {
    fn drop(&mut self) {
        *self.wake.lock().unwrap() = None;
        self.stop.store(true, Ordering::Release);
        if let Some(worker) = self.worker.take() {
            let _ = worker.join();
        }
    }
}

pub(crate) struct PresentTarget {
    swap: IDXGISwapChain1,
    graphics: Rc<D2dContext>,
    width: u32,
    height: u32,
}
impl PresentTarget {
    pub fn new(graphics: Rc<D2dContext>, hwnd: HWND, width: u32, height: u32) -> Result<Self> {
        unsafe {
            let dxgi: IDXGIDevice = graphics.d3d_device().cast()?;
            let factory: IDXGIFactory2 = dxgi.GetAdapter()?.GetParent()?;
            let swap = factory.CreateSwapChainForHwnd(
                graphics.d3d_device(),
                hwnd,
                &DXGI_SWAP_CHAIN_DESC1 {
                    Width: width,
                    Height: height,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    SampleDesc: DXGI_SAMPLE_DESC {
                        Count: 1,
                        Quality: 0,
                    },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_SEQUENTIAL,
                    AlphaMode: DXGI_ALPHA_MODE_IGNORE,
                    ..Default::default()
                },
                None,
                None,
            )?;
            factory.MakeWindowAssociation(hwnd, DXGI_MWA_NO_ALT_ENTER)?;
            Ok(Self {
                swap,
                graphics,
                width,
                height,
            })
        }
    }
    /// A flip swap chain rotates its buffers. Start each frame from the same
    /// clean desktop, never from the outgoing or previous preview.
    fn freeze(&self, image: &CapturedImage) -> Result<ID3D11Texture2D> {
        let desc = D3D11_TEXTURE2D_DESC {
            Width: image.width,
            Height: image.height,
            MipLevels: 1,
            ArraySize: 1,
            Format: DXGI_FORMAT_B8G8R8A8_UNORM,
            SampleDesc: DXGI_SAMPLE_DESC {
                Count: 1,
                Quality: 0,
            },
            Usage: D3D11_USAGE_IMMUTABLE,
            BindFlags: D3D11_BIND_SHADER_RESOURCE.0 as u32,
            ..Default::default()
        };
        let data = D3D11_SUBRESOURCE_DATA {
            pSysMem: image.pixels.as_ptr().cast(),
            SysMemPitch: image.width * 4,
            SysMemSlicePitch: 0,
        };
        let mut texture = None;
        unsafe {
            self.graphics
                .d3d_device()
                .CreateTexture2D(&desc, Some(&data), Some(&mut texture))?;
        }
        texture.context("Missing annotation backdrop")
    }

    fn present_mark(
        &self,
        backdrop: &ID3D11Texture2D,
        frame: &CapturedImage,
        preview: &MarkPreview<'_>,
        regions: &[D3D11_BOX],
    ) -> Result<()> {
        let ctx = self.graphics.immediate_context();
        unsafe {
            let dest: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            ctx.CopyResource(&dest, backdrop);
            for area in regions {
                let start = preview.offset(area.left, area.top);
                ctx.UpdateSubresource(
                    &dest,
                    0,
                    Some(area),
                    frame.pixels[start..].as_ptr().cast(),
                    frame.width * 4,
                    0,
                );
            }
            self.swap.Present(0, DXGI_PRESENT(0)).ok()?;
        }
        Ok(())
    }

    pub fn draw(&mut self, image: &CapturedImage) -> Result<()> {
        unsafe {
            if [self.width, self.height] != [image.width, image.height] {
                self.swap.ResizeBuffers(
                    0,
                    image.width,
                    image.height,
                    DXGI_FORMAT_UNKNOWN,
                    DXGI_SWAP_CHAIN_FLAG(0),
                )?;
                self.width = image.width;
                self.height = image.height;
            }
            let texture: ID3D11Texture2D = self.swap.GetBuffer(0)?;
            self.graphics.immediate_context().UpdateSubresource(
                &texture,
                0,
                None,
                image.pixels.as_ptr().cast(),
                image.width * 4,
                0,
            );
            self.swap.Present(0, DXGI_PRESENT(0)).ok()?;
            Ok(())
        }
    }
}

pub fn capture_source(source: CaptureSource) -> Result<CapturedImage> {
    thread::Builder::new()
        .name("orbment-capture".into())
        .spawn(move || {
            let _apartment = Apartment::new()?;
            CapturePipeline::new(source, false)?.next()
        })?
        .join()
        .map_err(|_| anyhow!("Capture worker panicked"))?
}

#[derive(Clone, Debug)]
pub struct WindowSnapshot {
    pub hwnd: isize,
    pub bounds: Rect,
}

pub fn window_snapshot(ignore: &[isize]) -> Result<Vec<WindowSnapshot>> {
    struct Context<'a> {
        ignore: &'a [isize],
        windows: Vec<WindowSnapshot>,
        desktop: Rect,
    }
    unsafe extern "system" fn collect(hwnd: HWND, param: LPARAM) -> BOOL {
        unsafe {
            let context = &mut *(param.0 as *mut Context<'_>);
            let mut class = [0u16; 128];
            let length = GetClassNameW(hwnd, &mut class).max(0) as usize;
            let class = String::from_utf16_lossy(&class[..length]);
            let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            if context.ignore.contains(&(hwnd.0 as isize))
                || class.starts_with("OrbmentCapture")
                || class.starts_with("OrbmentPin")
                || !IsWindowVisible(hwnd).as_bool()
                || IsIconic(hwnd).as_bool()
                || style & (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0)
                    == WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0
            {
                return TRUE;
            }
            let mut cloaked = 0u32;
            if DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut _, 4)
                .is_ok()
                && cloaked != 0
            {
                return TRUE;
            }
            let mut rect = RECT::default();
            if DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut rect as *mut _ as *mut _,
                size_of::<RECT>() as u32,
            )
            .is_err()
                && GetWindowRect(hwnd, &mut rect).is_err()
            {
                return TRUE;
            }
            if let Some(bounds) = rectangle(rect).intersection(context.desktop) {
                context.windows.push(WindowSnapshot {
                    hwnd: hwnd.0 as isize,
                    bounds,
                });
            }
            TRUE
        }
    }
    let mut context = Context {
        ignore,
        windows: Vec::new(),
        desktop: virtual_desktop(),
    };
    unsafe {
        EnumWindows(Some(collect), LPARAM(&mut context as *mut _ as isize))?;
    }
    Ok(context.windows)
}

fn contains_rect(outer: Rect, inner: Rect) -> bool {
    inner.width > 0.
        && inner.height > 0.
        && outer.x <= inner.x
        && outer.y <= inner.y
        && outer.x + outer.width >= inner.x + inner.width
        && outer.y + outer.height >= inner.y + inner.height
}

fn probe_window_alive(hwnd: HWND, saved: Rect) -> bool {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
        let mut current = RECT::default();
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut current as *mut _ as *mut _,
            size_of::<RECT>() as u32,
        )
        .is_ok()
            && contains_rect(rectangle(current), saved)
    }
}

fn hwnd_point_hierarchy(root: HWND, point: Point, clip: Rect) -> Vec<Rect> {
    unsafe {
        let mut current = root;
        let mut visited = HashSet::new();
        while visited.len() < 128 && visited.insert(current.0 as isize) {
            let mut client = POINT {
                x: point.x as i32,
                y: point.y as i32,
            };
            if !ScreenToClient(current, &mut client).as_bool() {
                break;
            }
            let child = ChildWindowFromPointEx(
                current,
                client,
                CWP_SKIPINVISIBLE | CWP_SKIPDISABLED | CWP_SKIPTRANSPARENT,
            );
            if child.is_invalid() || child == current || visited.contains(&(child.0 as isize)) {
                break;
            }
            current = child;
        }
        let mut rectangles = Vec::new();
        visited.clear();
        while visited.len() < 128 && visited.insert(current.0 as isize) {
            let mut rect = RECT::default();
            if GetWindowRect(current, &mut rect).is_ok()
                && let Some(rect) = rectangle(rect).intersection(clip)
                && rect.contains(point)
            {
                rectangles.push(rect);
            }
            if current == root {
                break;
            }
            let Ok(parent) = GetParent(current) else {
                break;
            };
            current = parent;
        }
        rectangles.retain(|rect| *rect != clip);
        rectangles.push(clip);
        rectangles.dedup();
        rectangles
    }
}

#[derive(Default)]
struct ProbeHealth {
    degraded: HashSet<isize>,
}
impl ProbeHealth {
    fn available(&self, hwnd: isize) -> bool {
        !self.degraded.contains(&hwnd)
    }
    fn record(&mut self, hwnd: isize, elapsed: Duration, succeeded: bool) -> bool {
        if !succeeded || elapsed > Duration::from_millis(300) {
            self.degraded.insert(hwnd);
        }
        self.available(hwnd)
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum NodeKind {
    #[default]
    Other,
    Structural,
    ListItem,
    TextFragment,
    MediaOrButton,
}

fn node_kind_from_uia(kind: UIA_CONTROLTYPE_ID) -> NodeKind {
    if kind == UIA_PaneControlTypeId || kind == UIA_GroupControlTypeId {
        NodeKind::Structural
    } else if kind == UIA_ListItemControlTypeId || kind == UIA_DataItemControlTypeId {
        NodeKind::ListItem
    } else if kind == UIA_TextControlTypeId
        || kind == UIA_HyperlinkControlTypeId
        || kind == UIA_DocumentControlTypeId
        || kind == UIA_CustomControlTypeId
        || kind == UIA_EditControlTypeId
    {
        NodeKind::TextFragment
    } else if kind == UIA_ImageControlTypeId || kind == UIA_ButtonControlTypeId {
        NodeKind::MediaOrButton
    } else {
        NodeKind::Other
    }
}

fn is_reliable_list_item_container(container: Rect, window_bounds: Rect) -> bool {
    let container_area = container.width * container.height;
    let window_area = window_bounds.width * window_bounds.height;
    container != window_bounds
        && container.width >= 16.
        && container.height >= 16.
        && (window_area <= 0. || container_area < window_area * 0.85)
}

fn should_promote_to_list_item(
    leaf_kind: NodeKind,
    leaf: Rect,
    container: Rect,
    window_bounds: Rect,
) -> bool {
    if !is_reliable_list_item_container(container, window_bounds) {
        return false;
    }
    let container_area = container.width * container.height;
    let leaf_area = leaf.width * leaf.height;
    if container_area <= leaf_area
        || !container
            .intersection(leaf)
            .is_some_and(|overlap| overlap.width * overlap.height >= leaf_area * 0.5)
    {
        return false;
    }
    match leaf_kind {
        NodeKind::TextFragment | NodeKind::Structural => true,
        NodeKind::MediaOrButton => {
            (leaf.width <= 80. && leaf.height <= 80.) || leaf_area <= container_area * 0.25
        }
        NodeKind::ListItem | NodeKind::Other => false,
    }
}

#[derive(Clone, Debug, PartialEq)]
struct QueryHit {
    rectangles: Vec<Rect>,
    default_level: usize,
    complete: bool,
    hit_list_item: bool,
}

struct CachedNode<Element = IUIAutomationElement> {
    element: Element,
    bounds: Rect,
    parent: Option<usize>,
    kind: NodeKind,
    children: Option<Vec<usize>>,
}

struct WindowTree<Element = IUIAutomationElement> {
    nodes: Vec<CachedNode<Element>>,
    revision: u64,
}

impl<Element> WindowTree<Element> {
    #[cfg(test)]
    fn query(
        &mut self,
        point: Point,
        load_children: impl FnMut(&mut Self, usize) -> bool,
    ) -> Vec<Rect> {
        self.query_with_default(point, load_children).rectangles
    }

    fn query_with_default(
        &mut self,
        point: Point,
        mut load_children: impl FnMut(&mut Self, usize) -> bool,
    ) -> QueryHit {
        const MAX_STEPS: usize = 80;
        let mut current = 0;
        let mut complete = false;
        for _ in 0..MAX_STEPS {
            if !load_children(self, current) {
                break;
            }
            if let Some(child) = self.hit_before(current, point, usize::MAX) {
                current = child;
            } else if let Some(alternative) = self.structural_alternative(current, point) {
                current = alternative;
            } else {
                complete = true;
                break;
            }
        }
        self.path_hit(current, complete)
    }

    fn query_cached(&self, point: Point) -> QueryHit {
        const MAX_STEPS: usize = 80;
        let mut current = 0;
        let mut complete = false;
        for _ in 0..MAX_STEPS {
            if self.nodes[current].children.is_none() {
                break;
            }
            if let Some(child) = self.hit_before(current, point, usize::MAX) {
                current = child;
            } else if let Some(alternative) = self.structural_alternative(current, point) {
                current = alternative;
            } else {
                complete = true;
                break;
            }
        }
        self.path_hit(current, complete)
    }

    fn geometry_snapshot(&self) -> WindowTree<()> {
        WindowTree {
            nodes: self
                .nodes
                .iter()
                .map(|node| CachedNode {
                    element: (),
                    bounds: node.bounds,
                    parent: node.parent,
                    kind: node.kind,
                    children: node.children.clone(),
                })
                .collect(),
            revision: self.revision,
        }
    }

    fn hit_before(&self, parent: usize, point: Point, before: usize) -> Option<usize> {
        self.nodes[parent]
            .children
            .as_ref()?
            .iter()
            .rev()
            .copied()
            .find(|&node| node < before && self.nodes[node].bounds.contains(point))
    }

    // Adapted from Snow Apps / snow-ui-selector (Copyright (C) 2026 mg-chao,
    // Apache-2.0, revision e7ba29839163). Modified for Orbment's bounds and child
    // lookup; see THIRD-PARTY-NOTICES.txt for the upstream file and license.
    fn structural_alternative(&self, mut current: usize, point: Point) -> Option<usize> {
        while let Some(parent) = self.nodes[current].parent {
            // Only a full-size layout layer may expose an earlier sibling branch.
            if self.nodes[current].kind != NodeKind::Structural
                || self.nodes[current].bounds != self.nodes[parent].bounds
            {
                return None;
            }
            if let Some(sibling) = self.hit_before(parent, point, current) {
                return Some(sibling);
            }
            current = parent;
        }
        None
    }

    fn path_hit(&self, mut current: usize, complete: bool) -> QueryHit {
        let bounds = self.nodes[0].bounds;
        let mut path = Vec::new();
        let mut kinds = Vec::new();
        loop {
            let node = &self.nodes[current];
            if node.bounds != bounds && node.bounds.width >= 16. && node.bounds.height >= 16. {
                if path.last() == Some(&node.bounds) {
                    if node.kind == NodeKind::ListItem
                        && let Some(last_kind) = kinds.last_mut()
                    {
                        *last_kind = NodeKind::ListItem;
                    }
                } else {
                    path.push(node.bounds);
                    kinds.push(node.kind);
                }
            }
            let Some(parent) = node.parent else {
                break;
            };
            current = parent;
        }
        path.push(bounds);
        kinds.push(self.nodes[0].kind);
        let default_level = if path.len() > 2 {
            let leaf = path[0];
            let leaf_kind = kinds[0];
            (1..path.len() - 1)
                .find(|&index| {
                    kinds[index] == NodeKind::ListItem
                        && should_promote_to_list_item(leaf_kind, leaf, path[index], bounds)
                })
                .unwrap_or(0)
        } else {
            0
        };
        let hit_list_item = kinds
            .get(default_level)
            .is_some_and(|&kind| kind == NodeKind::ListItem)
            && path
                .get(default_level)
                .is_some_and(|&rect| is_reliable_list_item_container(rect, bounds));
        QueryHit {
            rectangles: path,
            default_level,
            complete,
            hit_list_item,
        }
    }
}

impl WindowTree {
    fn load_children(
        &mut self,
        index: usize,
        request: &IUIAutomationCacheRequest,
        deadline: Instant,
        cancelled: &impl Fn() -> bool,
    ) -> bool {
        if Instant::now() >= deadline || cancelled() {
            return false;
        }
        if self.nodes[index].children.is_some() {
            return true;
        }
        let bounds = self.nodes[0].bounds;
        let element = self.nodes[index].element.clone();
        let mut children = Vec::new();
        let first_new = self.nodes.len();
        unsafe {
            // A timed-out or cancelled batch must never poison the cached tree.
            let updated = if index == 0 {
                element
            } else {
                let Ok(updated) = element.BuildUpdatedCache(request) else {
                    return false;
                };
                updated
            };
            let mut raw = std::ptr::null_mut();
            // S_OK + null is a normal UIA leaf, not a failed provider call.
            if (updated.vtable().GetCachedChildren)(updated.as_raw(), &mut raw).is_err() {
                return false;
            }
            if !raw.is_null() {
                let batch = IUIAutomationElementArray::from_raw(raw);
                let Ok(count) = batch.Length() else {
                    return false;
                };
                for i in 0..count {
                    if Instant::now() >= deadline || cancelled() || self.nodes.len() >= 32768 {
                        self.nodes.truncate(first_new);
                        return false;
                    }
                    let Ok(child) = batch.GetElement(i) else {
                        continue;
                    };
                    if !child.CachedIsOffscreen().is_ok_and(|v| !v.as_bool()) {
                        continue;
                    }
                    let Ok(rect) = child.CachedBoundingRectangle() else {
                        continue;
                    };
                    let Some(rect) = rectangle(rect).intersection(bounds) else {
                        continue;
                    };
                    let kind = child
                        .CachedControlType()
                        .map_or(NodeKind::Other, node_kind_from_uia);
                    children.push(self.nodes.len());
                    self.nodes.push(CachedNode {
                        element: child,
                        bounds: rect,
                        parent: Some(index),
                        kind,
                        children: None,
                    });
                }
            }
        }
        self.nodes[index].children = Some(children);
        self.revision = self.revision.wrapping_add(1);
        true
    }
}

struct ProbeRequest {
    hwnd: isize,
    point: Point,
    bounds: Rect,
    generation: u64,
    wake: isize,
}
struct ProbeResult {
    hwnd: isize,
    point: Point,
    generation: u64,
    valid: bool,
    rectangles: Vec<Rect>,
    default_level: usize,
    tree: Option<Arc<WindowTree<()>>>,
}
struct UiaProbe {
    request: Arc<(Mutex<Option<ProbeRequest>>, std::sync::Condvar)>,
    stop: Arc<AtomicBool>,
    results: mpsc::Receiver<ProbeResult>,
}
impl UiaProbe {
    fn new() -> Result<Self> {
        let request = Arc::new((Mutex::new(None::<ProbeRequest>), std::sync::Condvar::new()));
        let stop = Arc::new(AtomicBool::new(false));
        let (tx, results) = mpsc::channel();
        let pending = request.clone();
        let quitting = stop.clone();
        thread::Builder::new()
            .name("orbment-uia-probe".into())
            .spawn(move || {
                unsafe {
                    let _ =
                        SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
                }
                let apartment = Apartment::new().ok();
                let backend =
                    apartment.as_ref().and_then(|_| unsafe {
                        (|| -> windows::core::Result<(IUIAutomation2, IUIAutomationCacheRequest)> {
                        let automation: IUIAutomation2 =
                            CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
                        automation.SetConnectionTimeout(120)?;
                        automation.SetTransactionTimeout(120)?;
                        let cache = automation.CreateCacheRequest()?;
                        cache.SetTreeScope(TreeScope(TreeScope_Element.0 | TreeScope_Children.0))?;
                        cache.SetTreeFilter(&automation.ControlViewCondition()?)?;
                        cache.SetAutomationElementMode(AutomationElementMode_Full)?;
                        cache.AddProperty(UIA_BoundingRectanglePropertyId)?;
                        cache.AddProperty(UIA_IsOffscreenPropertyId)?;
                        cache.AddProperty(UIA_ControlTypePropertyId)?;
                        Ok((automation, cache))
                    })().ok()
                    });
                let mut health = ProbeHealth::default();
                let mut trees = HashMap::<isize, WindowTree>::new();
                let mut published = HashMap::<isize, (u64, Arc<WindowTree<()>>)>::new();
                loop {
                    let req = {
                        let mut guard = pending.0.lock().unwrap();
                        while guard.is_none() && !quitting.load(Ordering::Acquire) {
                            guard = pending.1.wait(guard).unwrap();
                        }
                        if quitting.load(Ordering::Acquire) {
                            break;
                        }
                        guard.take().unwrap()
                    };
                    let hwnd = HWND(req.hwnd as *mut _);
                    let mut valid = probe_window_alive(hwnd, req.bounds);
                    let mut rectangles = Vec::new();
                    let mut default_level = 0;
                    if !valid {
                        trees.remove(&req.hwnd);
                        published.remove(&req.hwnd);
                    } else if let Some((automation, cache_request)) = &backend
                        && health.available(req.hwnd)
                    {
                        let started = Instant::now();
                        if let std::collections::hash_map::Entry::Vacant(entry) =
                            trees.entry(req.hwnd)
                        {
                            // Provider calls stay on this worker, including liveness probes.
                            let responsive = unsafe {
                                !IsHungAppWindow(hwnd).as_bool()
                                    && SendMessageTimeoutW(
                                        hwnd,
                                        WM_NULL,
                                        WPARAM(0),
                                        LPARAM(0),
                                        SMTO_ABORTIFHUNG | SMTO_BLOCK,
                                        50,
                                        None,
                                    )
                                    .0 != 0
                            };
                            let element = responsive
                                .then(|| unsafe {
                                    automation.ElementFromHandleBuildCache(hwnd, cache_request)
                                })
                                .and_then(|result| result.ok());
                            if let Some(element) = element {
                                entry.insert(WindowTree {
                                    nodes: vec![CachedNode {
                                        element,
                                        bounds: req.bounds,
                                        parent: None,
                                        kind: NodeKind::Other,
                                        children: None,
                                    }],
                                    revision: 0,
                                });
                            }
                        }
                        if let Some(tree) = trees.get_mut(&req.hwnd) {
                            let deadline = Instant::now() + Duration::from_millis(180);
                            let hit = tree.query_with_default(req.point, |tree, current| {
                                tree.load_children(current, cache_request, deadline, &|| {
                                    quitting.load(Ordering::Acquire)
                                        || pending.0.lock().unwrap().is_some()
                                })
                            });
                            rectangles = hit.rectangles;
                            default_level = hit.default_level;
                        }
                        if !health.record(
                            req.hwnd,
                            started.elapsed(),
                            trees.contains_key(&req.hwnd),
                        ) {
                            trees.remove(&req.hwnd);
                            published.remove(&req.hwnd);
                            rectangles.clear();
                            default_level = 0;
                        }
                    }
                    // A provider can move or destroy its window while answering a query.
                    valid = valid && probe_window_alive(hwnd, req.bounds);
                    let mut cached_tree = None;
                    if valid {
                        if health.available(req.hwnd)
                            && let Some(tree) = trees.get(&req.hwnd)
                            && tree.nodes.len() > 1
                        {
                            let snapshot = match published.entry(req.hwnd) {
                                std::collections::hash_map::Entry::Occupied(entry)
                                    if entry.get().0 == tree.revision =>
                                {
                                    Arc::clone(&entry.get().1)
                                }
                                std::collections::hash_map::Entry::Occupied(mut entry) => {
                                    let snapshot = Arc::new(tree.geometry_snapshot());
                                    *entry.get_mut() = (tree.revision, Arc::clone(&snapshot));
                                    snapshot
                                }
                                std::collections::hash_map::Entry::Vacant(entry) => {
                                    let snapshot = Arc::new(tree.geometry_snapshot());
                                    entry.insert((tree.revision, Arc::clone(&snapshot)));
                                    snapshot
                                }
                            };
                            cached_tree = Some(snapshot);
                        }
                        if backend.is_none() || !health.available(req.hwnd) || rectangles.len() <= 1
                        {
                            rectangles = hwnd_point_hierarchy(hwnd, req.point, req.bounds);
                            default_level = 0;
                        }
                    } else {
                        trees.remove(&req.hwnd);
                        published.remove(&req.hwnd);
                        rectangles.clear();
                        default_level = 0;
                    }
                    if quitting.load(Ordering::Acquire) {
                        break;
                    }
                    if pending.0.lock().unwrap().is_some() {
                        continue;
                    }
                    let _ = tx.send(ProbeResult {
                        hwnd: req.hwnd,
                        point: req.point,
                        generation: req.generation,
                        valid,
                        rectangles,
                        default_level,
                        tree: cached_tree,
                    });
                    unsafe {
                        let _ = PostMessageW(
                            Some(HWND(req.wake as *mut _)),
                            PROBE_MESSAGE,
                            WPARAM(0),
                            LPARAM(0),
                        );
                    }
                }
            })?;
        Ok(Self {
            request,
            stop,
            results,
        })
    }
    fn submit(&self, request: ProbeRequest) {
        *self.request.0.lock().unwrap() = Some(request);
        self.request.1.notify_one();
    }
}
// Never join a provider blocked inside third-party UIA code on the UI thread.
impl Drop for UiaProbe {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Release);
        self.request.1.notify_one();
    }
}

#[derive(Clone, Debug, Default)]
pub enum SelectionShape {
    #[default]
    Rectangle,
    Rounded {
        radius: f64,
    },
    Polygon(Vec<Point>),
    Ratio {
        width: f64,
        height: f64,
    },
    Size {
        width: u32,
        height: u32,
    },
}
impl SelectionShape {
    fn constrain(&self, origin: Point, point: Point) -> Rect {
        let mut rect = Rect::from_points(origin, point);
        match self {
            Self::Ratio { width, height } if *width > 0.0 && *height > 0.0 => {
                rect.height = rect.width * height / width;
                if point.y < origin.y {
                    rect.y = origin.y - rect.height;
                }
            }
            Self::Size { width, height } => {
                rect.width = *width as f64;
                rect.height = *height as f64;
            }
            _ => {}
        }
        rect
    }
    fn includes(&self, point: Point, rect: Rect) -> bool {
        if !rect.contains(point) {
            return false;
        }
        match self {
            Self::Rounded { radius } => {
                let r = radius.max(0.0).min(rect.width / 2.0).min(rect.height / 2.0);
                let cx = point.x.clamp(rect.x + r, rect.x + rect.width - r);
                let cy = point.y.clamp(rect.y + r, rect.y + rect.height - r);
                (point.x - cx).powi(2) + (point.y - cy).powi(2) <= r * r
            }
            Self::Polygon(points) if points.len() >= 3 => {
                let mut inside = false;
                let mut previous = points[points.len() - 1];
                for current in points {
                    if (current.y > point.y) != (previous.y > point.y)
                        && point.x
                            < (previous.x - current.x) * (point.y - current.y)
                                / (previous.y - current.y)
                                + current.x
                    {
                        inside = !inside;
                    }
                    previous = *current;
                }
                inside
            }
            _ => true,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureAction {
    Confirm,
    Copy,
    Pin,
    Collage,
    Save,
    QuickSave,
    Longshot,
    Record,
    Ocr,
    QuickAsk,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ToolbarIcon {
    Rectangle,
    Rounded,
    Circle,
    Pen,
    Arrow,
    Text,
    Serial,
    Mosaic,
    Privacy,
    Eraser,
    Undo,
    Longshot,
    Record,
    Ocr,
    QuickAsk,
    Pin,
    Collage,
    Save,
    Cancel,
    Copy,
    Fill,
}
impl ToolbarIcon {
    fn annotation(self) -> bool {
        matches!(
            self,
            Self::Rectangle
                | Self::Rounded
                | Self::Circle
                | Self::Pen
                | Self::Arrow
                | Self::Text
                | Self::Serial
                | Self::Mosaic
                | Self::Eraser
        )
    }
    fn action(self) -> Option<CaptureAction> {
        Some(match self {
            Self::Copy => CaptureAction::Copy,
            Self::Pin => CaptureAction::Pin,
            Self::Collage => CaptureAction::Collage,
            Self::Save => CaptureAction::Save,
            Self::Longshot => CaptureAction::Longshot,
            Self::Record => CaptureAction::Record,
            Self::Ocr => CaptureAction::Ocr,
            Self::QuickAsk => CaptureAction::QuickAsk,
            _ => return None,
        })
    }
    pub(crate) fn title(self) -> &'static str {
        match self {
            Self::Rectangle => "矩形标注",
            Self::Rounded => "圆角矩形",
            Self::Circle => "椭圆",
            Self::Pen => "画笔",
            Self::Arrow => "箭头",
            Self::Text => "文字",
            Self::Serial => "序号",
            Self::Mosaic => "马赛克",
            Self::Privacy => "隐私遮挡",
            Self::Eraser => "橡皮擦",
            Self::Undo => "撤销 (Ctrl+Z)",
            Self::Longshot => "长截图 (L)",
            Self::Record => "区域录屏",
            Self::Ocr => "文字识别",
            Self::QuickAsk => "AI 提问",
            Self::Pin => "贴图到桌面 (F2)",
            Self::Collage => "加入拼图",
            Self::Save => "保存图片 (Ctrl+S)",
            Self::Cancel => "关闭 (Esc)",
            Self::Copy => "复制并完成 (Enter)",
            Self::Fill => "填充",
        }
    }
    fn from_config_id(id: &str) -> Option<Self> {
        Some(match id {
            "rectangle" => Self::Rectangle,
            "circle" => Self::Circle,
            "pen" => Self::Pen,
            "arrow" => Self::Arrow,
            "text" => Self::Text,
            "serial" => Self::Serial,
            "mosaic" => Self::Mosaic,
            "privacy" => Self::Privacy,
            "eraser" => Self::Eraser,
            "undo" => Self::Undo,
            "longshot" => Self::Longshot,
            "record" => Self::Record,
            "ocr" => Self::Ocr,
            "quick_ask" => Self::QuickAsk,
            "pin" => Self::Pin,
            "collage" => Self::Collage,
            "save" => Self::Save,
            "copy" => Self::Copy,
            "cancel" => Self::Cancel,
            _ => return None,
        })
    }
    fn group(self) -> u8 {
        match self {
            Self::Rectangle
            | Self::Rounded
            | Self::Circle
            | Self::Pen
            | Self::Arrow
            | Self::Text
            | Self::Serial
            | Self::Mosaic
            | Self::Privacy
            | Self::Eraser => 0,
            Self::Undo => 1,
            Self::Longshot | Self::Record | Self::Ocr | Self::QuickAsk => 2,
            Self::Pin | Self::Collage | Self::Save | Self::Copy | Self::Cancel | Self::Fill => 3,
        }
    }
}
#[cfg(test)]
const CAPTURE_TOOLS: [ToolbarIcon; 19] = [
    ToolbarIcon::Rectangle,
    ToolbarIcon::Circle,
    ToolbarIcon::Pen,
    ToolbarIcon::Arrow,
    ToolbarIcon::Text,
    ToolbarIcon::Serial,
    ToolbarIcon::Mosaic,
    ToolbarIcon::Privacy,
    ToolbarIcon::Eraser,
    ToolbarIcon::Undo,
    ToolbarIcon::Longshot,
    ToolbarIcon::Record,
    ToolbarIcon::Ocr,
    ToolbarIcon::QuickAsk,
    ToolbarIcon::Pin,
    ToolbarIcon::Collage,
    ToolbarIcon::Save,
    ToolbarIcon::Cancel,
    ToolbarIcon::Copy,
];
pub(crate) const CAPTURE_PANEL_BG: u32 = 0xfffdfcf9;
pub(crate) const CAPTURE_SIDEBAR_BG: u32 = 0xfff5f3ec;
pub(crate) const CAPTURE_MID_BG: u32 = 0xffeeebe2;
pub(crate) const CAPTURE_PRESSED_BG: u32 = 0xffe3e4dd;
pub(crate) const CAPTURE_TEXT_PRIMARY: u32 = 0xff1d2421;
pub(crate) const CAPTURE_TEXT_SECONDARY: u32 = 0xff64706b;
pub(crate) const CAPTURE_ACCENT: u32 = 0xff186a5b;
pub(crate) const CAPTURE_ACCENT_HOVER: u32 = 0xff14594c;
pub(crate) const CAPTURE_ACCENT_PRESSED: u32 = 0xff0f473d;
pub(crate) const CAPTURE_SELECTED_BG: u32 = 0xffe6ede6;
pub(crate) const CAPTURE_SELECTED_HOVER: u32 = 0xffdbe7dd;
pub(crate) const CAPTURE_SELECTED_PRESSED: u32 = 0xffcfe0d2;
pub(crate) const CAPTURE_BORDER: u32 = 0xffe3e4dd;
pub(crate) const CAPTURE_SWATCH_BORDER: u32 = 0xffcbd0c8;
const CAPTURE_DANGER: u32 = 0xffc63d38;
const CAPTURE_DANGER_HOVER: u32 = 0xfff9e8e7;
const CAPTURE_DANGER_PRESSED: u32 = 0xfff2d5d3;
const CAPTURE_SHADOW_RGB: u32 = 0x001d2421;
pub(crate) const CAPTURE_CONTROL_RADIUS: f64 = 8.0;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureBarItem {
    Tool(ToolbarIcon),
    More,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct CaptureDivider {
    pub(crate) x: f64,
    pub(crate) y0: f64,
    pub(crate) y1: f64,
}

#[derive(Clone, Debug)]
struct CaptureToolbarLayout {
    scale: f64,
    bar: Rect,
    bar_items: Vec<(CaptureBarItem, Rect)>,
    bar_dividers: Vec<CaptureDivider>,
    more: Option<Rect>,
    more_items: Vec<(ToolbarIcon, Rect)>,
    more_dividers: Vec<CaptureDivider>,
    properties: Rect,
    style_items: Vec<(usize, Rect)>,
    style_dividers: Vec<CaptureDivider>,
    mosaic_controls: bool,
    mosaic_strength_rect: Option<Rect>,
}

impl CaptureToolbarLayout {
    fn more_toggle_rect(&self) -> Option<Rect> {
        self.bar_items
            .iter()
            .find_map(|&(item, rect)| (item == CaptureBarItem::More).then_some(rect))
    }
    #[cfg(test)]
    fn tool_rect(&self, tool: ToolbarIcon) -> Option<Rect> {
        self.more_items
            .iter()
            .find_map(|&(item, rect)| (item == tool).then_some(rect))
            .or_else(|| {
                self.bar_items
                    .iter()
                    .find_map(|&(item, rect)| (item == CaptureBarItem::Tool(tool)).then_some(rect))
            })
    }
    fn tool_at(&self, point: Point) -> Option<ToolbarIcon> {
        self.more_items
            .iter()
            .find_map(|&(tool, rect)| rect.contains(point).then_some(tool))
            .or_else(|| {
                self.bar_items.iter().find_map(|&(item, rect)| match item {
                    CaptureBarItem::Tool(tool) if rect.contains(point) => Some(tool),
                    _ => None,
                })
            })
    }
    fn style_at(&self, point: Point) -> Option<usize> {
        self.style_items
            .iter()
            .find_map(|&(index, rect)| rect.contains(point).then_some(index))
    }
    fn hovered_item(&self, point: Point) -> Option<(CaptureBarItem, Rect)> {
        self.more_items
            .iter()
            .find_map(|&(tool, rect)| {
                rect.contains(point)
                    .then_some((CaptureBarItem::Tool(tool), rect))
            })
            .or_else(|| {
                self.bar_items
                    .iter()
                    .copied()
                    .find(|&(_, rect)| rect.contains(point))
            })
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct CaptureToolbarConfig {
    primary: Vec<ToolbarIcon>,
    more: Vec<ToolbarIcon>,
}

impl Default for CaptureToolbarConfig {
    fn default() -> Self {
        Self::from_config(&orbment_core::config::VisionCaptureToolbarConfig::default())
    }
}

impl CaptureToolbarConfig {
    fn from_config(config: &orbment_core::config::VisionCaptureToolbarConfig) -> Self {
        let (primary_ids, more_ids) = config.resolved();
        Self {
            primary: primary_ids
                .into_iter()
                .filter_map(ToolbarIcon::from_config_id)
                .collect(),
            more: more_ids
                .into_iter()
                .filter_map(ToolbarIcon::from_config_id)
                .collect(),
        }
    }
    fn has_more(&self) -> bool {
        !self.more.is_empty()
    }
    fn is_more_annotation(&self, tool: ToolbarIcon) -> bool {
        tool.annotation()
            && (self.more.contains(&tool)
                || (tool == ToolbarIcon::Rounded && self.more.contains(&ToolbarIcon::Rectangle)))
    }
}

fn more_tool_label(tool: ToolbarIcon) -> &'static str {
    match tool {
        ToolbarIcon::Rectangle => "矩形",
        ToolbarIcon::Rounded => "圆角矩形",
        ToolbarIcon::Circle => "椭圆",
        ToolbarIcon::Pen => "画笔",
        ToolbarIcon::Arrow => "箭头",
        ToolbarIcon::Text => "文字",
        ToolbarIcon::Serial => "序号",
        ToolbarIcon::Mosaic => "马赛克",
        ToolbarIcon::Privacy => "隐私遮挡",
        ToolbarIcon::Eraser => "橡皮擦",
        ToolbarIcon::Undo => "撤销",
        ToolbarIcon::Longshot => "长截图",
        ToolbarIcon::Record => "录屏",
        ToolbarIcon::Ocr => "文字识别",
        ToolbarIcon::QuickAsk => "AI 提问",
        ToolbarIcon::Pin => "贴图",
        ToolbarIcon::Collage => "加入拼图",
        ToolbarIcon::Save => "保存",
        ToolbarIcon::Cancel => "取消",
        ToolbarIcon::Copy => "复制",
        ToolbarIcon::Fill => "填充",
    }
}

fn capture_bar_item_width(item: CaptureBarItem, scale: f64) -> f64 {
    match item {
        CaptureBarItem::Tool(ToolbarIcon::Longshot) => 106. * scale,
        CaptureBarItem::Tool(ToolbarIcon::Copy) => 38. * scale,
        _ => 32. * scale,
    }
}

fn capture_bar_item_gap(prev: CaptureBarItem, next: CaptureBarItem, scale: f64) -> f64 {
    if matches!(
        prev,
        CaptureBarItem::Tool(ToolbarIcon::Longshot | ToolbarIcon::Copy)
    ) || matches!(
        next,
        CaptureBarItem::Tool(ToolbarIcon::Copy | ToolbarIcon::Cancel)
    ) {
        4. * scale
    } else {
        2. * scale
    }
}

fn build_bar_groups(toolbar: &CaptureToolbarConfig) -> Vec<Vec<CaptureBarItem>> {
    let mut groups: Vec<(u8, Vec<CaptureBarItem>)> = Vec::with_capacity(4);
    for &tool in &toolbar.primary {
        let group = tool.group();
        if let Some((last_group, items)) = groups.last_mut()
            && *last_group == group
        {
            items.push(CaptureBarItem::Tool(tool));
        } else {
            groups.push((group, vec![CaptureBarItem::Tool(tool)]));
        }
    }
    if toolbar.has_more() {
        if let Some((_, items)) = groups.iter_mut().rev().find(|(group, _)| *group == 0) {
            items.push(CaptureBarItem::More);
        } else {
            groups.insert(0, (0, vec![CaptureBarItem::More]));
        }
    }
    groups.into_iter().map(|(_, items)| items).collect()
}

fn layout_bar_items(
    toolbar: &CaptureToolbarConfig,
    scale: f64,
    max_width: f64,
) -> (f64, f64, Vec<(CaptureBarItem, Rect)>, Vec<CaptureDivider>) {
    let groups = build_bar_groups(toolbar);
    let pad_x = 7. * scale;
    let pad_y = 6. * scale;
    let item_h = 32. * scale;
    let row_gap = 6. * scale;
    let divider_span = 11. * scale;
    let mut items = Vec::with_capacity(toolbar.primary.len() + usize::from(toolbar.has_more()));
    let mut dividers = Vec::with_capacity(groups.len().saturating_sub(1));
    let mut row = 0usize;
    let mut cursor_x = pad_x;
    let mut row_has_items = false;
    let mut max_right = pad_x;

    for group in &groups {
        let mut group_w = 0.;
        for (idx, &item) in group.iter().enumerate() {
            if idx > 0 {
                group_w += capture_bar_item_gap(group[idx - 1], item, scale);
            }
            group_w += capture_bar_item_width(item, scale);
        }
        if row_has_items {
            if cursor_x + divider_span + group_w + pad_x <= max_width {
                let row_y = pad_y + row as f64 * (item_h + row_gap);
                dividers.push(CaptureDivider {
                    x: cursor_x + divider_span / 2.,
                    y0: row_y + 7. * scale,
                    y1: row_y + item_h - 7. * scale,
                });
                cursor_x += divider_span;
            } else {
                row += 1;
                cursor_x = pad_x;
                row_has_items = false;
            }
        }
        let mut prev_in_group: Option<CaptureBarItem> = None;
        for &item in group {
            let width = capture_bar_item_width(item, scale);
            let mut gap = prev_in_group.map_or(0., |prev| capture_bar_item_gap(prev, item, scale));
            if row_has_items && cursor_x + gap + width + pad_x > max_width {
                row += 1;
                cursor_x = pad_x;
                gap = 0.;
            }
            let row_y = pad_y + row as f64 * (item_h + row_gap);
            items.push((item, ui_rect(cursor_x + gap, row_y, width, item_h)));
            cursor_x += gap + width;
            max_right = max_right.max(cursor_x);
            row_has_items = true;
            prev_in_group = Some(item);
        }
    }
    let width = max_right + pad_x;
    let height = pad_y * 2. + (row + 1) as f64 * item_h + row as f64 * row_gap;
    (width, height, items, dividers)
}

fn layout_more_items(
    more: &[ToolbarIcon],
    scale: f64,
    max_width: f64,
) -> (f64, f64, Vec<(ToolbarIcon, Rect)>, Vec<CaptureDivider>) {
    if more.is_empty() {
        return (0., 0., Vec::new(), Vec::new());
    }
    let mut groups: Vec<(u8, Vec<ToolbarIcon>)> = Vec::with_capacity(2);
    for &tool in more {
        let group = tool.group();
        if let Some((last_group, items)) = groups.last_mut()
            && *last_group == group
        {
            items.push(tool);
        } else {
            groups.push((group, vec![tool]));
        }
    }
    let pad_x = 7. * scale;
    let pad_y = 6. * scale;
    let item_h = 32. * scale;
    let item_gap = 2. * scale;
    let row_gap = 6. * scale;
    let divider_span = 11. * scale;
    let item_width = |tool: ToolbarIcon| match tool {
        ToolbarIcon::Privacy | ToolbarIcon::Ocr | ToolbarIcon::QuickAsk | ToolbarIcon::Collage => {
            92. * scale
        }
        ToolbarIcon::Mosaic | ToolbarIcon::Eraser | ToolbarIcon::Longshot => 78. * scale,
        _ => 68. * scale,
    };
    let mut items = Vec::with_capacity(more.len());
    let mut dividers = Vec::with_capacity(groups.len().saturating_sub(1));
    let mut row = 0usize;
    let mut cursor_x = pad_x;
    let mut row_has_items = false;
    let mut max_right = pad_x;

    for (_, group) in &groups {
        let mut group_w = 0.;
        for (idx, &tool) in group.iter().enumerate() {
            if idx > 0 {
                group_w += item_gap;
            }
            group_w += item_width(tool);
        }
        if row_has_items {
            if cursor_x + divider_span + group_w + pad_x <= max_width {
                let row_y = pad_y + row as f64 * (item_h + row_gap);
                dividers.push(CaptureDivider {
                    x: cursor_x + divider_span / 2.,
                    y0: row_y + 7. * scale,
                    y1: row_y + item_h - 7. * scale,
                });
                cursor_x += divider_span;
            } else {
                row += 1;
                cursor_x = pad_x;
                row_has_items = false;
            }
        }
        let mut first_in_group = true;
        for &tool in group {
            let width = item_width(tool);
            let mut gap = if first_in_group { 0. } else { item_gap };
            if row_has_items && cursor_x + gap + width + pad_x > max_width {
                row += 1;
                cursor_x = pad_x;
                gap = 0.;
            }
            let row_y = pad_y + row as f64 * (item_h + row_gap);
            items.push((tool, ui_rect(cursor_x + gap, row_y, width, item_h)));
            cursor_x += gap + width;
            max_right = max_right.max(cursor_x);
            row_has_items = true;
            first_in_group = false;
        }
    }
    let width = max_right + pad_x;
    let height = pad_y * 2. + (row + 1) as f64 * item_h + row as f64 * row_gap;
    (width, height, items, dividers)
}

fn layout_style_items(
    scale: f64,
    max_width: f64,
) -> (f64, f64, Vec<(usize, Rect)>, Vec<CaptureDivider>) {
    let groups: [&[usize]; 3] = [
        &[0, 1, 2, 3],
        &[4, 5, 6, 7, 8],
        &[9, 10, 11, 12, 13, 14, 15],
    ];
    let pad_x = 7. * scale;
    let pad_y = 6. * scale;
    let item_h = 28. * scale;
    let item_gap = 2. * scale;
    let row_gap = 6. * scale;
    let divider_span = 9. * scale;
    let item_width = |index: usize| {
        if index < 9 { 28. * scale } else { 26. * scale }
    };
    let mut items = Vec::with_capacity(16);
    let mut dividers = Vec::with_capacity(2);
    let mut row = 0usize;
    let mut cursor_x = pad_x;
    let mut row_has_items = false;
    let mut max_right = pad_x;

    for group in groups {
        let mut group_w = 0.;
        for (idx, &index) in group.iter().enumerate() {
            if idx > 0 {
                group_w += item_gap;
            }
            group_w += item_width(index);
        }
        if row_has_items {
            if cursor_x + divider_span + group_w + pad_x <= max_width {
                let row_y = pad_y + row as f64 * (item_h + row_gap);
                dividers.push(CaptureDivider {
                    x: cursor_x + divider_span / 2.,
                    y0: row_y + 6. * scale,
                    y1: row_y + item_h - 6. * scale,
                });
                cursor_x += divider_span;
            } else {
                row += 1;
                cursor_x = pad_x;
                row_has_items = false;
            }
        }
        let mut first_in_group = true;
        for &index in group {
            let width = item_width(index);
            let mut gap = if first_in_group { 0. } else { item_gap };
            if row_has_items && cursor_x + gap + width + pad_x > max_width {
                row += 1;
                cursor_x = pad_x;
                gap = 0.;
            }
            let row_y = pad_y + row as f64 * (item_h + row_gap);
            items.push((index, ui_rect(cursor_x + gap, row_y, width, item_h)));
            cursor_x += gap + width;
            max_right = max_right.max(cursor_x);
            row_has_items = true;
            first_in_group = false;
        }
    }
    let width = max_right + pad_x;
    let height = pad_y * 2. + (row + 1) as f64 * item_h + row as f64 * row_gap;
    (width, height, items, dividers)
}

pub(crate) struct MosaicStyleBarLayout {
    pub(crate) width: f64,
    pub(crate) height: f64,
    pub(crate) items: Vec<(usize, Rect)>,
    pub(crate) dividers: Vec<CaptureDivider>,
    pub(crate) strength_rect: Rect,
}

pub(crate) fn mosaic_mode_short_label(mode: MosaicMode) -> &'static str {
    match mode {
        MosaicMode::Pixel => "像素",
        MosaicMode::Gaussian => "模糊",
        MosaicMode::Solid => "纯色",
        MosaicMode::Stripe => "条纹",
        MosaicMode::Dot => "波点",
        MosaicMode::Grid => "格纹",
        MosaicMode::Sticker => "星星",
    }
}

pub(crate) fn layout_mosaic_style_items(scale: f64, max_width: f64) -> MosaicStyleBarLayout {
    let pad_x = 7. * scale;
    let pad_y = 6. * scale;
    let item_h = 28. * scale;
    let item_gap = 2. * scale;
    let row_gap = 6. * scale;
    let divider_span = 9. * scale;
    let mode_w = 38. * scale;
    let step_w = 26. * scale;
    let value_w = 30. * scale;
    let color_w = 26. * scale;
    let strength_group_w = step_w * 2. + value_w + item_gap * 2.;

    let mut items = Vec::with_capacity(16);
    let mut dividers = Vec::with_capacity(2);
    let mut row = 0usize;
    let mut cursor_x = pad_x;
    let mut row_has_items = false;
    let mut max_right = pad_x;

    let place_group_break = |group_w: f64,
                             row: &mut usize,
                             cursor_x: &mut f64,
                             row_has_items: &mut bool,
                             dividers: &mut Vec<CaptureDivider>| {
        if *row_has_items {
            if *cursor_x + divider_span + group_w + pad_x <= max_width {
                let row_y = pad_y + *row as f64 * (item_h + row_gap);
                dividers.push(CaptureDivider {
                    x: *cursor_x + divider_span / 2.,
                    y0: row_y + 6. * scale,
                    y1: row_y + item_h - 6. * scale,
                });
                *cursor_x += divider_span;
            } else {
                *row += 1;
                *cursor_x = pad_x;
                *row_has_items = false;
            }
        }
    };

    // Group 1: 7 mosaic modes (indices 0..=6)
    let mut first_in_group = true;
    for index in 0..MosaicMode::ALL.len() {
        let mut gap = if first_in_group { 0. } else { item_gap };
        if row_has_items && cursor_x + gap + mode_w + pad_x > max_width {
            row += 1;
            cursor_x = pad_x;
            gap = 0.;
        }
        let row_y = pad_y + row as f64 * (item_h + row_gap);
        items.push((index, ui_rect(cursor_x + gap, row_y, mode_w, item_h)));
        cursor_x += gap + mode_w;
        max_right = max_right.max(cursor_x);
        row_has_items = true;
        first_in_group = false;
    }

    // Group 2: strength − / value / + (indices 7 and 8)
    place_group_break(
        strength_group_w,
        &mut row,
        &mut cursor_x,
        &mut row_has_items,
        &mut dividers,
    );
    let row_y = pad_y + row as f64 * (item_h + row_gap);
    items.push((7, ui_rect(cursor_x, row_y, step_w, item_h)));
    cursor_x += step_w + item_gap;
    let strength_rect = ui_rect(cursor_x, row_y, value_w, item_h);
    cursor_x += value_w + item_gap;
    items.push((8, ui_rect(cursor_x, row_y, step_w, item_h)));
    cursor_x += step_w;
    max_right = max_right.max(cursor_x);
    row_has_items = true;

    // Group 3: 7 fill colors (indices 9..=15)
    let color_group_w = color_w * COLORS.len() as f64 + item_gap * (COLORS.len() - 1) as f64;
    place_group_break(
        color_group_w,
        &mut row,
        &mut cursor_x,
        &mut row_has_items,
        &mut dividers,
    );
    let mut first_color = true;
    for index in 9..16 {
        let mut gap = if first_color { 0. } else { item_gap };
        if row_has_items && cursor_x + gap + color_w + pad_x > max_width {
            row += 1;
            cursor_x = pad_x;
            gap = 0.;
        }
        let row_y = pad_y + row as f64 * (item_h + row_gap);
        items.push((index, ui_rect(cursor_x + gap, row_y, color_w, item_h)));
        cursor_x += gap + color_w;
        max_right = max_right.max(cursor_x);
        row_has_items = true;
        first_color = false;
    }

    let width = max_right + pad_x;
    let height = pad_y * 2. + (row + 1) as f64 * item_h + row as f64 * row_gap;
    MosaicStyleBarLayout {
        width,
        height,
        items,
        dividers,
        strength_rect,
    }
}
pub(crate) const COLORS: [u32; 7] = [
    0xff1677ff, 0xfff5222d, 0xfffaad14, 0xff52c41a, 0xff13c2c2, 0xff262626, 0xffffffff,
];
pub(crate) const WIDTHS: [f64; 5] = [2.0, 4.0, 8.0, 12.0, 18.0];
const COLOR_FORMATS: [&str; 9] = [
    "%HEX", "%RGB", "%HSL", "%HSB", "%CMYK", "%Oklab", "%Oklch", "%Lab", "%BGR",
];

pub(crate) fn ui_rect(x: f64, y: f64, width: f64, height: f64) -> Rect {
    Rect {
        x,
        y,
        width,
        height,
    }
}

pub(crate) struct UiCanvas(tiny_skia::Pixmap, tiny_skia::Transform);
impl UiCanvas {
    pub(crate) fn new(width: u32, height: u32) -> Result<Self> {
        Ok(Self(
            tiny_skia::Pixmap::new(width, height).context("Cannot allocate screenshot UI")?,
            tiny_skia::Transform::identity(),
        ))
    }
    fn paint(color: u32) -> tiny_skia::Paint<'static> {
        let mut paint = tiny_skia::Paint::default();
        paint.set_color_rgba8(
            (color >> 16) as u8,
            (color >> 8) as u8,
            color as u8,
            (color >> 24) as u8,
        );
        paint
    }
    fn path(&mut self, path: tiny_skia::Path, color: u32, stroke: Option<f32>) {
        if let Some(width) = stroke {
            self.0.stroke_path(
                &path,
                &Self::paint(color),
                &tiny_skia::Stroke {
                    width,
                    line_cap: tiny_skia::LineCap::Round,
                    line_join: tiny_skia::LineJoin::Round,
                    ..Default::default()
                },
                self.1,
                None,
            );
        } else {
            self.0.fill_path(
                &path,
                &Self::paint(color),
                tiny_skia::FillRule::Winding,
                self.1,
                None,
            );
        }
    }
    pub(crate) fn rounded(&mut self, rect: Rect, radius: f64, color: u32, stroke: Option<f32>) {
        let (x, y, w, h) = (
            rect.x as f32,
            rect.y as f32,
            rect.width as f32,
            rect.height as f32,
        );
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let r = (radius as f32).min(w / 2.0).min(h / 2.0).max(0.0);
        let mut p = tiny_skia::PathBuilder::new();
        p.move_to(x + r, y);
        p.line_to(x + w - r, y);
        p.quad_to(x + w, y, x + w, y + r);
        p.line_to(x + w, y + h - r);
        p.quad_to(x + w, y + h, x + w - r, y + h);
        p.line_to(x + r, y + h);
        p.quad_to(x, y + h, x, y + h - r);
        p.line_to(x, y + r);
        p.quad_to(x, y, x + r, y);
        p.close();
        if let Some(path) = p.finish() {
            self.path(path, color, stroke);
        }
    }
    pub(crate) fn circle(&mut self, x: f64, y: f64, radius: f64, color: u32, stroke: Option<f32>) {
        if let Some(path) = tiny_skia::PathBuilder::from_circle(x as f32, y as f32, radius as f32) {
            self.path(path, color, stroke);
        }
    }
    pub(crate) fn line(&mut self, points: &[(f64, f64)], color: u32, width: f32) {
        let Some(first) = points.first() else { return };
        let mut p = tiny_skia::PathBuilder::new();
        p.move_to(first.0 as f32, first.1 as f32);
        for point in &points[1..] {
            p.line_to(point.0 as f32, point.1 as f32);
        }
        if let Some(path) = p.finish() {
            self.path(path, color, Some(width));
        }
    }
    fn panel_scaled(&mut self, rect: Rect, radius: f64, scale: f64) {
        for (spread, alpha) in [(3.0, 8), (2.0, 12), (1.0, 18)] {
            let spread = spread * scale;
            self.rounded(
                ui_rect(
                    rect.x - spread,
                    rect.y + 2. * scale - spread,
                    rect.width + spread * 2.,
                    rect.height + spread * 2.,
                ),
                radius + 2. * scale,
                (alpha << 24) | 0x0f172a,
                None,
            );
        }
        self.rounded(rect, radius, 0xfff8fafc, None);
        self.rounded(rect, radius, 0xffcbd5e1, Some(scale as f32));
    }
    pub(crate) fn capture_panel(&mut self, rect: Rect, scale: f64) {
        let radius = CAPTURE_CONTROL_RADIUS * scale;
        for (spread, alpha) in [(3.0, 5), (2.0, 9), (1.0, 14)] {
            let spread = spread * scale;
            self.rounded(
                ui_rect(
                    rect.x - spread,
                    rect.y + 2. * scale - spread,
                    rect.width + spread * 2.,
                    rect.height + spread * 2.,
                ),
                radius + 2. * scale,
                (alpha << 24) | CAPTURE_SHADOW_RGB,
                None,
            );
        }
        self.rounded(rect, radius, CAPTURE_PANEL_BG, None);
        let inset = 0.5 * scale;
        self.rounded(
            ui_rect(
                rect.x + inset,
                rect.y + inset,
                (rect.width - inset * 2.).max(0.),
                (rect.height - inset * 2.).max(0.),
            ),
            (radius - inset).max(0.),
            CAPTURE_BORDER,
            Some(scale as f32),
        );
    }
    fn capture_badge(&mut self, rect: Rect, scale: f64, border_color: u32, border_width: f64) {
        let radius = CAPTURE_CONTROL_RADIUS * scale;
        for (spread, alpha) in [(2.0, 6), (1.0, 12)] {
            let spread = spread * scale;
            self.rounded(
                ui_rect(
                    rect.x - spread,
                    rect.y + 1.5 * scale - spread,
                    rect.width + spread * 2.,
                    rect.height + spread * 2.,
                ),
                radius + 1.5 * scale,
                (alpha << 24) | CAPTURE_SHADOW_RGB,
                None,
            );
        }
        self.rounded(rect, radius, CAPTURE_PANEL_BG, None);
        let inset = 0.5 * border_width * scale;
        self.rounded(
            ui_rect(
                rect.x + inset,
                rect.y + inset,
                (rect.width - inset * 2.).max(0.),
                (rect.height - inset * 2.).max(0.),
            ),
            (radius - inset).max(0.),
            border_color,
            Some((border_width * scale) as f32),
        );
    }
    pub(crate) fn capture_tooltip_box(&mut self, text: &tiny_skia::Pixmap, rect: Rect, scale: f64) {
        self.capture_badge(rect, scale, CAPTURE_BORDER, 1.0);
        self.centered(text, rect);
    }
    pub(crate) fn capture_divider(&mut self, divider: CaptureDivider, scale: f64) {
        self.line(
            &[(divider.x, divider.y0), (divider.x, divider.y1)],
            CAPTURE_BORDER,
            scale as f32,
        );
    }
    fn more_dots_icon(&mut self, rect: Rect, scale: f64, color: u32) {
        let cx = rect.x + rect.width / 2.;
        let cy = rect.y + rect.height / 2.;
        let spacing = 5.5 * scale;
        let radius = 1.75 * scale;
        for dx in [-spacing, 0., spacing] {
            self.circle(cx + dx, cy, radius, color, None);
        }
    }
    pub(crate) fn icon_scaled(
        &mut self,
        icon: ToolbarIcon,
        x: f64,
        y: f64,
        scale: f64,
        color: u32,
    ) {
        let previous = self.1;
        self.1 = tiny_skia::Transform::from_scale(scale as f32, scale as f32)
            .post_translate(x as f32, y as f32);
        self.icon(icon, 0.0, 0.0, color);
        self.1 = previous;
    }
    pub(crate) fn icon(&mut self, icon: ToolbarIcon, x: f64, y: f64, color: u32) {
        let line = |this: &mut Self, pts: &[(f64, f64)]| {
            this.line(
                &pts.iter().map(|(a, b)| (x + a, y + b)).collect::<Vec<_>>(),
                color,
                2.1,
            );
        };
        match icon {
            ToolbarIcon::Rectangle | ToolbarIcon::Rounded => {
                self.rounded(
                    ui_rect(x + 4., y + 5., 16., 14.),
                    if icon == ToolbarIcon::Rounded {
                        4.
                    } else {
                        0.5
                    },
                    color,
                    Some(2.1),
                );
            }
            ToolbarIcon::Circle => self.circle(x + 12., y + 12., 8., color, Some(2.1)),
            ToolbarIcon::Pen => {
                line(
                    self,
                    &[
                        (4., 20.),
                        (5., 14.),
                        (16., 3.),
                        (21., 8.),
                        (10., 19.),
                        (4., 20.),
                    ],
                );
                line(self, &[(14., 5.), (19., 10.)]);
            }
            ToolbarIcon::Arrow => {
                line(self, &[(5., 19.), (19., 5.)]);
                line(self, &[(9., 5.), (19., 5.), (19., 15.)]);
            }
            ToolbarIcon::Text => {
                line(self, &[(4., 5.), (20., 5.)]);
                line(self, &[(12., 5.), (12., 20.)]);
                line(self, &[(8., 20.), (16., 20.)]);
            }
            ToolbarIcon::Serial => {
                self.circle(x + 12., y + 12., 9., color, Some(2.1));
                line(self, &[(9., 9.), (12., 7.), (12., 17.)]);
                line(self, &[(9., 17.), (15., 17.)]);
            }
            ToolbarIcon::Mosaic => {
                for row in 0..3 {
                    for col in 0..3 {
                        self.rounded(
                            ui_rect(x + 4. + col as f64 * 6., y + 4. + row as f64 * 6., 4., 4.),
                            0.5,
                            if (row + col) % 2 == 0 {
                                color
                            } else {
                                (color & 0xffffff) | 0x60000000
                            },
                            None,
                        );
                    }
                }
            }
            ToolbarIcon::Privacy => {
                let mut p = tiny_skia::PathBuilder::new();
                p.move_to((x + 12.) as f32, (y + 3.5) as f32);
                p.line_to((x + 19.) as f32, (y + 6.2) as f32);
                p.line_to((x + 19.) as f32, (y + 11.5) as f32);
                p.cubic_to(
                    (x + 19.) as f32,
                    (y + 16.) as f32,
                    (x + 15.8) as f32,
                    (y + 19.) as f32,
                    (x + 12.) as f32,
                    (y + 20.8) as f32,
                );
                p.cubic_to(
                    (x + 8.2) as f32,
                    (y + 19.) as f32,
                    (x + 5.) as f32,
                    (y + 16.) as f32,
                    (x + 5.) as f32,
                    (y + 11.5) as f32,
                );
                p.line_to((x + 5.) as f32, (y + 6.2) as f32);
                p.close();
                if let Some(path) = p.finish() {
                    self.path(path.clone(), (color & 0x00ffffff) | 0x18000000, None);
                    self.path(path, color, Some(2.1));
                }
                self.rounded(ui_rect(x + 8.5, y + 10., 7., 2.1), 0.9, color, None);
                self.rounded(ui_rect(x + 9.5, y + 13.5, 5., 1.8), 0.9, color, None);
            }
            ToolbarIcon::Eraser => {
                line(
                    self,
                    &[
                        (3., 14.),
                        (13., 4.),
                        (21., 12.),
                        (13., 20.),
                        (9., 20.),
                        (3., 14.),
                    ],
                );
                line(self, &[(8., 9.), (16., 17.)]);
                line(self, &[(13., 20.), (22., 20.)]);
            }
            ToolbarIcon::Undo => {
                let mut p = tiny_skia::PathBuilder::new();
                p.move_to((x + 5.) as f32, (y + 9.) as f32);
                p.cubic_to(
                    (x + 20.) as f32,
                    (y + 2.) as f32,
                    (x + 25.) as f32,
                    (y + 22.) as f32,
                    (x + 10.) as f32,
                    (y + 20.) as f32,
                );
                if let Some(path) = p.finish() {
                    self.path(path, color, Some(2.1));
                }
                line(self, &[(5., 3.), (5., 9.), (11., 9.)]);
            }
            ToolbarIcon::Longshot => {
                self.rounded(ui_rect(x + 5., y + 3., 14., 18.), 2., color, Some(2.1));
                line(self, &[(12., 6.), (12., 18.)]);
                line(self, &[(9., 15.), (12., 18.), (15., 15.)]);
            }
            ToolbarIcon::Record => {
                self.rounded(ui_rect(x + 3., y + 6., 12., 12.), 2., color, Some(2.1));
                line(self, &[(15., 9.), (21., 6.), (21., 18.), (15., 15.)]);
            }
            ToolbarIcon::Ocr => {
                for pts in [
                    &[(3., 8.), (3., 3.), (8., 3.)][..],
                    &[(16., 3.), (21., 3.), (21., 8.)],
                    &[(3., 16.), (3., 21.), (8., 21.)],
                    &[(16., 21.), (21., 21.), (21., 16.)],
                ] {
                    line(self, pts);
                }
                line(self, &[(7., 17.), (12., 7.), (17., 17.)]);
                line(self, &[(9., 14.), (15., 14.)]);
            }
            ToolbarIcon::QuickAsk => {
                line(
                    self,
                    &[
                        (19., 12.),
                        (19., 19.),
                        (10., 19.),
                        (5., 22.),
                        (5., 18.),
                        (3., 18.),
                        (3., 5.),
                        (12., 5.),
                    ],
                );
                line(
                    self,
                    &[
                        (18., 2.),
                        (19., 6.),
                        (23., 7.),
                        (19., 8.),
                        (18., 12.),
                        (17., 8.),
                        (13., 7.),
                        (17., 6.),
                        (18., 2.),
                    ],
                );
            }
            ToolbarIcon::Pin => {
                line(
                    self,
                    &[
                        (9., 3.),
                        (20., 14.),
                        (16., 14.),
                        (12., 18.),
                        (6., 12.),
                        (10., 8.),
                        (9., 3.),
                    ],
                );
                line(self, &[(9., 15.), (3., 21.)]);
            }
            ToolbarIcon::Collage => {
                self.rounded(ui_rect(x + 3.5, y + 3.5, 17., 17.), 2., color, Some(2.1));
                line(self, &[(11.5, 4.), (11.5, 20.)]);
                line(self, &[(11.5, 12.), (20., 12.)]);
            }
            ToolbarIcon::Save => {
                line(self, &[(12., 3.), (12., 16.)]);
                line(self, &[(7., 11.), (12., 16.), (17., 11.)]);
                line(self, &[(4., 16.), (4., 21.), (20., 21.), (20., 16.)]);
            }
            ToolbarIcon::Cancel => {
                line(self, &[(5., 5.), (19., 19.)]);
                line(self, &[(19., 5.), (5., 19.)]);
            }
            ToolbarIcon::Copy => {
                self.rounded(ui_rect(x + 7., y + 7., 13., 14.), 1.5, color, Some(2.1));
                line(
                    self,
                    &[(16., 7.), (16., 3.), (3., 3.), (3., 17.), (7., 17.)],
                );
            }
            ToolbarIcon::Fill => {
                line(
                    self,
                    &[(4., 12.), (12., 4.), (20., 12.), (12., 20.), (4., 12.)],
                );
                self.line(&[(x + 6., y + 13.), (x + 18., y + 13.)], color, 4.);
            }
        }
    }
    pub(crate) fn pixmap(&mut self, pixmap: &tiny_skia::Pixmap, x: f64, y: f64) {
        self.0.draw_pixmap(
            x.round() as i32,
            y.round() as i32,
            pixmap.as_ref(),
            &tiny_skia::PixmapPaint::default(),
            tiny_skia::Transform::identity(),
            None,
        );
    }
    pub(crate) fn centered(&mut self, pixmap: &tiny_skia::Pixmap, rect: Rect) {
        self.pixmap(
            pixmap,
            rect.x + (rect.width - f64::from(pixmap.width())) / 2.,
            rect.y + (rect.height - f64::from(pixmap.height())) / 2.,
        );
    }
    fn tooltip_box(&mut self, text: &tiny_skia::Pixmap, rect: Rect, scale: f64) {
        self.rounded(rect, 8. * scale, 0xf218191c, None);
        self.rounded(rect, 8. * scale, 0xff383c47, Some(scale as f32));
        self.centered(text, rect);
    }
    pub(crate) fn present_layered(self, hwnd: HWND) -> Result<()> {
        let dib = Dib::new(self.0.width(), self.0.height())?;
        let mut pixels = self.0.take();
        for pixel in pixels.as_chunks_mut::<4>().0 {
            pixel.swap(0, 2);
        }
        unsafe {
            std::ptr::copy_nonoverlapping(pixels.as_ptr(), dib.bits, pixels.len());
        }
        dib.present_layered(hwnd)
    }
    pub(crate) fn image(self) -> CapturedImage {
        let (width, height) = (self.0.width(), self.0.height());
        let mut pixels = self.0.take();
        for p in pixels.as_chunks_mut::<4>().0 {
            if p[3] != 0 {
                for c in 0..3 {
                    p[c] = (p[c] as u32 * 255 / p[3] as u32).min(255) as u8;
                }
            }
            p.swap(0, 2);
        }
        CapturedImage {
            width,
            height,
            pixels,
        }
    }
}

pub(crate) fn composite_image(target: &mut CapturedImage, source: &CapturedImage, x: i32, y: i32) {
    for sy in 0.max(-y)..(source.height as i32).min(target.height as i32 - y) {
        for sx in 0.max(-x)..(source.width as i32).min(target.width as i32 - x) {
            let s = &source.pixels[(sy as usize * source.width as usize + sx as usize) * 4..][..4];
            let d = &mut target.pixels
                [((sy + y) as usize * target.width as usize + (sx + x) as usize) * 4..][..4];
            let alpha = s[3] as u32;
            if alpha == 0 {
                continue;
            }
            if alpha == 255 {
                d.copy_from_slice(s);
                continue;
            }
            let out = alpha + d[3] as u32 * (255 - alpha) / 255;
            for c in 0..3 {
                d[c] = ((s[c] as u32 * alpha + d[c] as u32 * d[3] as u32 * (255 - alpha) / 255)
                    / out) as u8;
            }
            d[3] = out as u8;
        }
    }
}

fn tooltip_bounds(text: &tiny_skia::Pixmap, anchor: Point, scale: f64, viewport: Rect) -> Rect {
    let width = f64::from(text.width()) + 24. * scale;
    let height = (f64::from(text.height()) + 14. * scale).max(36. * scale);
    let x = (anchor.x - width / 2.).clamp(
        viewport.x + 4. * scale,
        (viewport.x + viewport.width - width - 4. * scale).max(viewport.x + 4. * scale),
    );
    let y = (anchor.y - height - 6. * scale).max(viewport.y + 4. * scale);
    ui_rect(x, y, width, height)
}

pub(crate) fn capture_tooltip_bounds(
    text: &tiny_skia::Pixmap,
    button: Rect,
    stack_top: f64,
    stack_bottom: f64,
    scale: f64,
    viewport: Rect,
) -> Rect {
    let width = f64::from(text.width()) + 20. * scale;
    let height = (f64::from(text.height()) + 12. * scale).max(30. * scale);
    let margin = 4. * scale;
    let x = (button.x + button.width / 2. - width / 2.).clamp(
        viewport.x + margin,
        (viewport.x + viewport.width - width - margin).max(viewport.x + margin),
    );
    let above = stack_top - height - 6. * scale;
    let below = stack_bottom + 6. * scale;
    let y = if above >= viewport.y + margin {
        above
    } else if below + height + margin <= viewport.y + viewport.height {
        below
    } else {
        (viewport.y + viewport.height - height - margin).max(viewport.y + margin)
    };
    ui_rect(x, y, width, height)
}

fn local_canvas_bounds(rectangles: &[Rect], viewport: Rect, padding: f64) -> Option<Rect> {
    let first = *rectangles.first()?;
    let (mut left, mut top) = (first.x, first.y);
    let (mut right, mut bottom) = (first.x + first.width, first.y + first.height);
    for rect in &rectangles[1..] {
        left = left.min(rect.x);
        top = top.min(rect.y);
        right = right.max(rect.x + rect.width);
        bottom = bottom.max(rect.y + rect.height);
    }
    let left = (left - padding).floor().max(viewport.x);
    let top = (top - padding).floor().max(viewport.y);
    let right = (right + padding).ceil().min(viewport.x + viewport.width);
    let bottom = (bottom + padding).ceil().min(viewport.y + viewport.height);
    (right > left && bottom > top).then(|| ui_rect(left, top, right - left, bottom - top))
}

fn fill_ui_rect(image: &mut CapturedImage, rect: Rect, color: u32) {
    let Some(rect) = rect.intersection(ui_rect(
        0.,
        0.,
        f64::from(image.width),
        f64::from(image.height),
    )) else {
        return;
    };
    let left = rect.x.floor() as usize;
    let right = ((rect.x + rect.width).ceil() as usize).min(image.width as usize);
    let top = rect.y.floor() as usize;
    let bottom = ((rect.y + rect.height).ceil() as usize).min(image.height as usize);
    let pixel = color.to_le_bytes();
    for row in top..bottom {
        let start = (row * image.width as usize + left) * 4;
        let end = (row * image.width as usize + right) * 4;
        for destination in image.pixels[start..end].as_chunks_mut::<4>().0 {
            *destination = pixel;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CapturePhase {
    Selecting,
    Editing,
}
#[derive(Clone, Copy)]
enum SelectionDrag {
    Move {
        start: Point,
        rect: Rect,
    },
    Resize {
        handle: usize,
        active_handle: usize,
        rect: Rect,
    },
}

#[derive(Clone)]
enum MarkDrag {
    Move {
        last: Point,
    },
    Handle {
        handle: usize,
        active_handle: usize,
        origin: Point,
        original: Box<Mark>,
    },
}

const SMART_CLICK_WAIT: Duration = Duration::from_millis(220);

#[derive(Clone, Copy, Debug, PartialEq)]
struct ManualSelectionLock {
    hwnd: Option<isize>,
    rect: Rect,
}

#[derive(Clone, Copy, Debug, PartialEq)]
struct PendingSmartClick {
    point: Point,
    generation: u64,
    hwnd: isize,
    deadline: Instant,
}

struct CaptureEditor {
    phase: CapturePhase,
    scene: Scene,
    tool: Option<ToolbarIcon>,
    style: MarkStyle,
    mosaic: MosaicSettings,
    points: Vec<Point>,
    drag: Option<SelectionDrag>,
    mark_drag: Option<MarkDrag>,
    text: Option<ArrowCommentEditor>,
    probe_point: Option<Point>,
    probe_window: Option<isize>,
    manual_lock: Option<ManualSelectionLock>,
    pending_click: Option<PendingSmartClick>,
    smart_resolved: bool,
    selecting_dragged: bool,
    pressed_tool: Option<ToolbarIcon>,
    pressed_style: Option<usize>,
    pressed_more: bool,
    more_open: bool,
    pressing_controls: bool,
}
impl Default for CaptureEditor {
    fn default() -> Self {
        Self {
            phase: CapturePhase::Selecting,
            scene: Scene::default(),
            tool: None,
            style: MarkStyle {
                argb: COLORS[0],
                width: 4.,
                ..Default::default()
            },
            mosaic: MosaicSettings::default(),
            points: Vec::new(),
            drag: None,
            mark_drag: None,
            text: None,
            probe_point: None,
            probe_window: None,
            manual_lock: None,
            pending_click: None,
            smart_resolved: false,
            selecting_dragged: false,
            pressed_tool: None,
            pressed_style: None,
            pressed_more: false,
            more_open: false,
            pressing_controls: false,
        }
    }
}
impl CaptureEditor {
    fn sync_from_mark(&mut self, mark: &Mark) {
        self.style = mark.style.clone();
        if let MarkKind::Mosaic { mode, strength, .. }
        | MarkKind::AutoMosaic { mode, strength, .. } = mark.kind
        {
            self.mosaic.mode = mode;
            self.mosaic.set_strength_for(mode, strength);
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CaptureTextKind {
    Color,
    Coordinate,
}

pub enum CaptureEvent {
    LongshotRegion(Rect),
    Selected {
        image: CapturedImage,
        rect: Rect,
        action: CaptureAction,
    },
    TextCopied {
        text: String,
        kind: CaptureTextKind,
    },
    Cancelled,
    Error(String),
}

#[derive(Default)]
struct SelectionHistory(Mutex<Option<Rect>>);
impl SelectionHistory {
    fn remember(&self, event: &CaptureEvent) {
        if let CaptureEvent::Selected { rect, action, .. } = event
            && !matches!(action, CaptureAction::Longshot | CaptureAction::Record)
        {
            *self.0.lock().unwrap() = Some(*rect);
        }
    }
    fn last(&self) -> Option<Rect> {
        *self.0.lock().unwrap()
    }
}
static SELECTION_HISTORY: SelectionHistory = SelectionHistory(Mutex::new(None));

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum CaptureKey {
    Handled,
    Cancel,
    Image(CaptureAction),
    Text(CaptureTextKind),
}

#[derive(Clone, Copy, Default)]
struct KeyFlags {
    control: bool,
    shift: bool,
    alt: bool,
    repeat: bool,
}

const LONGSHOT_SELECT_HINT: &str = "长截图：框选后松手开始，Esc 退出";

fn is_key_repeat(lparam: LPARAM) -> bool {
    (lparam.0 & (1 << 30)) != 0
}

#[derive(Clone, Debug, PartialEq)]
enum PrivacyShapeKey {
    Rectangle,
    Rounded(f64),
    Polygon(Vec<Point>),
    Ratio(f64, f64),
    Size(u32, u32),
}

impl From<&SelectionShape> for PrivacyShapeKey {
    fn from(shape: &SelectionShape) -> Self {
        match shape {
            SelectionShape::Rectangle => Self::Rectangle,
            SelectionShape::Rounded { radius } => Self::Rounded(*radius),
            SelectionShape::Polygon(points) => Self::Polygon(points.clone()),
            SelectionShape::Ratio { width, height } => Self::Ratio(*width, *height),
            SelectionShape::Size { width, height } => Self::Size(*width, *height),
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
struct CapturePrivacySnapshot {
    selection: Rect,
    shape: PrivacyShapeKey,
    scene_revision: u64,
}

struct OverlayState {
    windows: Vec<isize>,
    snapshots: Vec<WindowSnapshot>,
    monitors: Vec<(Monitor, Arc<CapturedImage>)>,
    selection: Option<Rect>,
    origin: Option<Point>,
    cursor: Point,
    shape: SelectionShape,
    hierarchy: Vec<Rect>,
    default_level: usize,
    level: usize,
    window_trees: HashMap<isize, Arc<WindowTree<()>>>,
    generation: u64,
    probe: UiaProbe,
    events: Vec<CaptureEvent>,
    finished: bool,
    longshot_on_release: bool,
    had_menu: bool,
    wake: Option<isize>,
    passive: bool,
    mask: u32,
    color_format: usize,
    smart: bool,
    toolbar: CaptureToolbarConfig,
    default_mosaic: MosaicSettings,
    editing: CaptureEditor,
    preview_epoch: u64,
    privacy: PrivacySession<CapturePrivacySnapshot>,
}
struct ControlSprite {
    pixels: CapturedImage,
    x: i32,
    y: i32,
}

impl ControlSprite {
    fn paint(&self, frame: &mut CapturedImage, x: i32, y: i32) {
        composite_image(frame, &self.pixels, self.x - x, self.y - y);
    }
}

enum PreviewUnderlay {
    Source(Arc<CapturedImage>),
    Clipped(CapturedImage),
}

impl PreviewUnderlay {
    fn row_slice(&self, x: usize, y: usize, width_bytes: usize, clip: Rect) -> &[u8] {
        match self {
            Self::Source(image) => {
                let off = (y * image.width as usize + x) * 4;
                &image.pixels[off..off + width_bytes]
            }
            Self::Clipped(image) => {
                let lx = x - clip.x as usize;
                let ly = y - clip.y as usize;
                let off = (ly * image.width as usize + lx) * 4;
                &image.pixels[off..off + width_bytes]
            }
        }
    }
}

struct PreviewOverlay {
    bounds: Option<D3D11_BOX>,
    label: Option<tiny_skia::Pixmap>,
}

struct MarkBackdrop {
    controls: Vec<ControlSprite>,
    epoch: u64,
    texture: ID3D11Texture2D,
    // With no older marks, the immutable screen capture is already our CPU base.
    underlay: PreviewUnderlay,
    overlays: Vec<PreviewOverlay>,
}

struct MarkPreview<'a> {
    mark: Mark,
    under: &'a [Mark],
    over: &'a [Mark],
    clip: Rect,
    label: Option<tiny_skia::Pixmap>,
    selected: bool,
}

fn boxes_intersect(a: &D3D11_BOX, b: &D3D11_BOX) -> bool {
    a.left < b.right && b.left < a.right && a.top < b.bottom && b.top < a.bottom
}

pub(crate) fn overlay_bounds(
    mark: &Mark,
    label: Option<&tiny_skia::Pixmap>,
    clip: Rect,
) -> Option<D3D11_BOX> {
    let pad = (mark.style.width * 0.5 + 2.).ceil().max(2.);
    let shift = |point: Point| Point {
        x: point.x + clip.x,
        y: point.y + clip.y,
    };
    let shift_rect =
        |rect: Rect| ui_rect(rect.x + clip.x, rect.y + clip.y, rect.width, rect.height);
    let area = match &mark.kind {
        MarkKind::Rectangle { .. }
        | MarkKind::RoundedRectangle { .. }
        | MarkKind::Ellipse { .. } => {
            let b = shift_rect(mark.bounds());
            ui_rect(
                b.x - pad,
                b.y - pad,
                b.width + pad * 2.,
                b.height + pad * 2.,
            )
        }
        MarkKind::Brush { points } | MarkKind::Highlighter { points } => {
            if points.is_empty() {
                return None;
            }
            let b = shift_rect(mark.bounds());
            ui_rect(
                b.x - pad,
                b.y - pad,
                b.width + pad * 2.,
                b.height + pad * 2.,
            )
        }
        MarkKind::Arrow { points, comment } | MarkKind::Polyline { points, comment } => {
            if points.is_empty() {
                return None;
            }
            let b = shift_rect(mark.bounds());
            let mut combined = ui_rect(
                b.x - pad,
                b.y - pad,
                b.width + pad * 2.,
                b.height + pad * 2.,
            );
            if matches!(mark.kind, MarkKind::Arrow { .. })
                && let Some(head) = arrow_head_points(points, mark.style.width)
            {
                combined = union_rect(combined, points_bounds(&head.map(shift), pad));
            }
            if let Some(label) = label
                && let Some(pos) = comment
                    .as_ref()
                    .and_then(|c| placement(points, c.orientation))
            {
                combined = union_rect(
                    combined,
                    rotated_label_bounds(
                        shift(pos.center),
                        f64::from(label.width()),
                        f64::from(label.height()),
                        pos.angle,
                    ),
                );
            }
            combined
        }
        MarkKind::Text {
            position, angle, ..
        } => {
            let label = label?;
            let center = Point {
                x: clip.x + position.x + f64::from(label.width()) * 0.5,
                y: clip.y + position.y + f64::from(label.height()) * 0.5,
            };
            rotated_label_bounds(
                center,
                f64::from(label.width()),
                f64::from(label.height()),
                *angle,
            )
        }
        MarkKind::Sequence { center, radius, .. } => {
            let r = radius + 2.;
            let c = shift(*center);
            let mut combined = ui_rect(c.x - r, c.y - r, r * 2., r * 2.);
            if let Some(label) = label {
                let half_w = f64::from(label.width()) * 0.5 + 2.;
                let half_h = f64::from(label.height()) * 0.5 + 2.;
                combined = union_rect(
                    combined,
                    ui_rect(c.x - half_w, c.y - half_h, half_w * 2., half_h * 2.),
                );
            }
            combined
        }
        _ => clip,
    };
    clip_box(clip, area)
}

fn clip_box(clip: Rect, area: Rect) -> Option<D3D11_BOX> {
    let left = area.x.floor().max(clip.x);
    let top = area.y.floor().max(clip.y);
    let right = (area.x + area.width).ceil().min(clip.x + clip.width);
    let bottom = (area.y + area.height).ceil().min(clip.y + clip.height);
    (right > left && bottom > top).then_some(D3D11_BOX {
        left: left as u32,
        top: top as u32,
        front: 0,
        right: right as u32,
        bottom: bottom as u32,
        back: 1,
    })
}

fn add_clip_box(boxes: &mut Vec<D3D11_BOX>, clip: Rect, area: Rect) {
    if let Some(area) = clip_box(clip, area) {
        boxes.push(area);
    }
}

fn box_area(area: &D3D11_BOX) -> u64 {
    u64::from(area.right.saturating_sub(area.left))
        * u64::from(area.bottom.saturating_sub(area.top))
}

fn points_bounds(points: &[Point], pad: f64) -> Rect {
    let first = points[0];
    let (mut min_x, mut min_y, mut max_x, mut max_y) = (first.x, first.y, first.x, first.y);
    for point in &points[1..] {
        min_x = min_x.min(point.x);
        min_y = min_y.min(point.y);
        max_x = max_x.max(point.x);
        max_y = max_y.max(point.y);
    }
    ui_rect(
        min_x - pad,
        min_y - pad,
        max_x - min_x + pad * 2.,
        max_y - min_y + pad * 2.,
    )
}

fn union_rect(a: Rect, b: Rect) -> Rect {
    let x = a.x.min(b.x);
    let y = a.y.min(b.y);
    let right = (a.x + a.width).max(b.x + b.width);
    let bottom = (a.y + a.height).max(b.y + b.height);
    ui_rect(x, y, right - x, bottom - y)
}

fn rotated_label_bounds(center: Point, width: f64, height: f64, angle: f64) -> Rect {
    let (sin, cos) = angle.sin_cos();
    let half_w = (width * cos.abs() + height * sin.abs()) * 0.5 + 2.;
    let half_h = (width * sin.abs() + height * cos.abs()) * 0.5 + 2.;
    ui_rect(
        center.x - half_w,
        center.y - half_h,
        half_w * 2.,
        half_h * 2.,
    )
}

fn add_segment_boxes(boxes: &mut Vec<D3D11_BOX>, clip: Rect, a: Point, b: Point, pad: f64) {
    let dx = (b.x - a.x).abs();
    let dy = (b.y - a.y).abs();
    if dx > 2. * pad && dy > 2. * pad && (dx + 2. * pad) * (dy + 2. * pad) > 65_536. {
        let steps = ((dx.max(dy) / 160.).ceil() as usize).clamp(2, 16);
        for index in 0..steps {
            let t0 = index as f64 / steps as f64;
            let t1 = (index + 1) as f64 / steps as f64;
            let p0 = Point {
                x: a.x + (b.x - a.x) * t0,
                y: a.y + (b.y - a.y) * t0,
            };
            let p1 = Point {
                x: a.x + (b.x - a.x) * t1,
                y: a.y + (b.y - a.y) * t1,
            };
            add_clip_box(boxes, clip, points_bounds(&[p0, p1], pad));
        }
    } else {
        add_clip_box(boxes, clip, points_bounds(&[a, b], pad));
    }
}

impl MarkPreview<'_> {
    fn offset(&self, x: u32, y: u32) -> usize {
        let dx = (x - self.clip.x as u32) as usize;
        let dy = (y - self.clip.y as u32) as usize;
        (dy * self.clip.width as usize + dx) * 4
    }

    fn regions(&self) -> Vec<D3D11_BOX> {
        PreviewGeometry {
            mark: &self.mark,
            label: self.label.as_ref(),
            clip: self.clip,
            selected: self.selected,
        }
        .regions()
    }
}

/// Both the screenshot overlay and scaled pins need the same stroke and
/// selection bounds. Only the final projection into a window differs.
pub(crate) struct PreviewGeometry<'a> {
    pub mark: &'a Mark,
    pub label: Option<&'a tiny_skia::Pixmap>,
    pub clip: Rect,
    pub selected: bool,
}

impl PreviewGeometry<'_> {
    /// Dirty bands cover antialiasing, selection chrome, arrowheads, rotated labels and mosaic blocks.
    pub(crate) fn regions(&self) -> Vec<D3D11_BOX> {
        let pad = (self.mark.style.width * 0.5 + 2.).ceil().max(7.);
        let shift = |point: Point| Point {
            x: point.x + self.clip.x,
            y: point.y + self.clip.y,
        };
        let shift_rect = |rect: Rect| {
            ui_rect(
                rect.x + self.clip.x,
                rect.y + self.clip.y,
                rect.width,
                rect.height,
            )
        };
        let mut boxes = Vec::with_capacity(4);
        match &self.mark.kind {
            MarkKind::Rectangle { .. } | MarkKind::RoundedRectangle { .. } => {
                let b = shift_rect(self.mark.bounds());
                let radius = match self.mark.kind {
                    MarkKind::RoundedRectangle { radius, .. } => radius.ceil(),
                    _ => 0.,
                };
                let left = (b.x - pad).floor();
                let top = (b.y - pad).floor();
                let right = (b.x + b.width + pad).ceil();
                let bottom = (b.y + b.height + pad).ceil();
                let width = right - left;
                let height = bottom - top;
                let band = 2. * pad + radius + 1.;
                if self.mark.style.fill || width <= 2. * band || height <= 2. * band {
                    add_clip_box(&mut boxes, self.clip, ui_rect(left, top, width, height));
                } else {
                    add_clip_box(&mut boxes, self.clip, ui_rect(left, top, width, band));
                    add_clip_box(
                        &mut boxes,
                        self.clip,
                        ui_rect(left, bottom - band, width, band),
                    );
                    add_clip_box(
                        &mut boxes,
                        self.clip,
                        ui_rect(left, top + band, band, height - 2. * band),
                    );
                    add_clip_box(
                        &mut boxes,
                        self.clip,
                        ui_rect(right - band, top + band, band, height - 2. * band),
                    );
                }
            }
            MarkKind::Ellipse { bounds } => {
                let b = shift_rect(*bounds);
                let left = (b.x - pad).floor();
                let top = (b.y - pad).floor();
                let right = (b.x + b.width + pad).ceil();
                let bottom = (b.y + b.height + pad).ceil();
                let rx = b.width * 0.5;
                let ry = b.height * 0.5;
                let hx = 0.7 * rx - pad;
                let hy = 0.7 * ry - pad;
                if !self.mark.style.fill && hx > 16. && hy > 16. {
                    let cx = b.x + rx;
                    let cy = b.y + ry;
                    let hole_left = (cx - hx).ceil();
                    let hole_right = (cx + hx).floor();
                    let hole_top = (cy - hy).ceil();
                    let hole_bottom = (cy + hy).floor();
                    if hole_right > hole_left && hole_bottom > hole_top {
                        add_clip_box(
                            &mut boxes,
                            self.clip,
                            ui_rect(left, top, right - left, hole_top - top),
                        );
                        add_clip_box(
                            &mut boxes,
                            self.clip,
                            ui_rect(left, hole_bottom, right - left, bottom - hole_bottom),
                        );
                        add_clip_box(
                            &mut boxes,
                            self.clip,
                            ui_rect(left, hole_top, hole_left - left, hole_bottom - hole_top),
                        );
                        add_clip_box(
                            &mut boxes,
                            self.clip,
                            ui_rect(
                                hole_right,
                                hole_top,
                                right - hole_right,
                                hole_bottom - hole_top,
                            ),
                        );
                        return boxes;
                    }
                }
                add_clip_box(
                    &mut boxes,
                    self.clip,
                    ui_rect(left, top, right - left, bottom - top),
                );
            }
            MarkKind::Arrow { points, comment } | MarkKind::Polyline { points, comment } => {
                if points.len() == 1 {
                    add_clip_box(
                        &mut boxes,
                        self.clip,
                        points_bounds(&[shift(points[0])], pad),
                    );
                } else {
                    for pair in points.windows(2) {
                        add_segment_boxes(
                            &mut boxes,
                            self.clip,
                            shift(pair[0]),
                            shift(pair[1]),
                            pad,
                        );
                    }
                }
                if matches!(self.mark.kind, MarkKind::Arrow { .. })
                    && let Some(head) = arrow_head_points(points, self.mark.style.width)
                {
                    add_clip_box(&mut boxes, self.clip, points_bounds(&head.map(shift), pad));
                }
                if let Some(label) = &self.label
                    && let Some(pos) = comment
                        .as_ref()
                        .and_then(|c| placement(points, c.orientation))
                {
                    add_clip_box(
                        &mut boxes,
                        self.clip,
                        rotated_label_bounds(
                            shift(pos.center),
                            f64::from(label.width()),
                            f64::from(label.height()),
                            pos.angle,
                        ),
                    );
                }
            }
            MarkKind::Brush { points } | MarkKind::Highlighter { points } => {
                if points.is_empty() {
                    return boxes;
                }
                let b = shift_rect(self.mark.bounds());
                let full = ui_rect(
                    b.x - pad,
                    b.y - pad,
                    b.width + pad * 2.,
                    b.height + pad * 2.,
                );
                let Some(full_box) = clip_box(self.clip, full) else {
                    return boxes;
                };
                let full_area = box_area(&full_box);
                if points.len() >= 3 && full_area > 65_536 {
                    let mut split = Vec::with_capacity(16);
                    if self.selected {
                        if b.width <= 14. || b.height <= 14. {
                            add_clip_box(
                                &mut split,
                                self.clip,
                                ui_rect(b.x - 7., b.y - 7., b.width + 14., b.height + 14.),
                            );
                        } else {
                            add_clip_box(
                                &mut split,
                                self.clip,
                                ui_rect(b.x - 7., b.y - 7., b.width + 14., 14.),
                            );
                            add_clip_box(
                                &mut split,
                                self.clip,
                                ui_rect(b.x - 7., b.y + b.height - 7., b.width + 14., 14.),
                            );
                            add_clip_box(
                                &mut split,
                                self.clip,
                                ui_rect(b.x - 7., b.y + 7., 14., b.height - 14.),
                            );
                            add_clip_box(
                                &mut split,
                                self.clip,
                                ui_rect(b.x + b.width - 7., b.y + 7., 14., b.height - 14.),
                            );
                        }
                    }
                    let chunk_segs = (points.len() - 1).div_ceil(12);
                    let mut start = 0;
                    while start + 1 < points.len() {
                        let end = (start + chunk_segs).min(points.len() - 1);
                        let mut first = shift(points[start]);
                        let (mut min_x, mut min_y, mut max_x, mut max_y) =
                            (first.x, first.y, first.x, first.y);
                        for point in &points[start + 1..=end] {
                            first = shift(*point);
                            min_x = min_x.min(first.x);
                            min_y = min_y.min(first.y);
                            max_x = max_x.max(first.x);
                            max_y = max_y.max(first.y);
                        }
                        add_clip_box(
                            &mut split,
                            self.clip,
                            ui_rect(
                                min_x - pad,
                                min_y - pad,
                                max_x - min_x + pad * 2.,
                                max_y - min_y + pad * 2.,
                            ),
                        );
                        start = end;
                    }
                    if split.iter().map(box_area).sum::<u64>() < full_area * 3 / 4 {
                        return split;
                    }
                }
                boxes.push(full_box);
            }
            MarkKind::Text {
                position, angle, ..
            } => {
                let b = shift_rect(self.mark.bounds());
                let mut combined = ui_rect(b.x - 7., b.y - 7., b.width + 14., b.height + 14.);
                let caret = ui_rect(
                    self.clip.x + position.x + 2.,
                    self.clip.y + position.y + 2.,
                    4.,
                    self.mark.style.font.size + 4.,
                );
                combined = union_rect(combined, caret);
                if let Some(label) = &self.label {
                    let center = Point {
                        x: self.clip.x + position.x + f64::from(label.width()) * 0.5,
                        y: self.clip.y + position.y + f64::from(label.height()) * 0.5,
                    };
                    combined = union_rect(
                        combined,
                        rotated_label_bounds(
                            center,
                            f64::from(label.width()),
                            f64::from(label.height()),
                            *angle,
                        ),
                    );
                }
                add_clip_box(&mut boxes, self.clip, combined);
            }
            MarkKind::Mosaic { bounds, .. } => {
                let b = shift_rect(*bounds);
                add_clip_box(
                    &mut boxes,
                    self.clip,
                    ui_rect(b.x - 7., b.y - 7., b.width + 14., b.height + 14.),
                );
            }
            _ => {
                let b = shift_rect(self.mark.bounds());
                add_clip_box(
                    &mut boxes,
                    self.clip,
                    ui_rect(
                        b.x - pad,
                        b.y - pad,
                        b.width + pad * 2.,
                        b.height + pad * 2.,
                    ),
                );
            }
        }
        boxes
    }
}

impl MarkPreview<'_> {
    fn prepare(
        &self,
        source: &Arc<CapturedImage>,
        frame: &mut CapturedImage,
    ) -> Result<(PreviewUnderlay, Vec<PreviewOverlay>)> {
        let mut overlays = Vec::with_capacity(self.over.len());
        for mark in self.over {
            let label = mark_label_bgra(mark)?;
            let bounds = overlay_bounds(mark, label.as_ref(), self.clip);
            overlays.push(PreviewOverlay { bounds, label });
        }
        let clip_size = (self.clip.width as u32, self.clip.height as u32);
        if self.under.is_empty() {
            if self.over.is_empty() {
                let start = self.clip.x as usize * 4;
                let count = self.clip.width as usize * 4;
                for y in self.clip.y as usize..(self.clip.y + self.clip.height) as usize {
                    let off = y * frame.width as usize * 4 + start;
                    frame.pixels[off..off + count]
                        .copy_from_slice(&source.pixels[off..off + count]);
                }
            } else {
                let mut backdrop = source.crop(self.clip)?;
                draw_overlay_marks_bgra(
                    &mut backdrop,
                    clip_size,
                    self.over
                        .iter()
                        .zip(&overlays)
                        .map(|(mark, layer)| (mark, layer.label.as_ref())),
                )?;
                blit_opaque(frame, &backdrop, self.clip.x as usize, self.clip.y as usize);
            }
            Ok((PreviewUnderlay::Source(Arc::clone(source)), overlays))
        } else {
            let under = Scene::render_opaque(self.under, source.crop(self.clip)?, None)?;
            if self.over.is_empty() {
                blit_opaque(frame, &under, self.clip.x as usize, self.clip.y as usize);
            } else {
                let mut backdrop = under.clone();
                draw_overlay_marks_bgra(
                    &mut backdrop,
                    clip_size,
                    self.over
                        .iter()
                        .zip(&overlays)
                        .map(|(mark, layer)| (mark, layer.label.as_ref())),
                )?;
                blit_opaque(frame, &backdrop, self.clip.x as usize, self.clip.y as usize);
            }
            Ok((PreviewUnderlay::Clipped(under), overlays))
        }
    }

    fn paint(
        &self,
        underlay: &PreviewUnderlay,
        overlays: &[PreviewOverlay],
        frame: &mut CapturedImage,
        regions: &[D3D11_BOX],
    ) -> Result<()> {
        if regions.is_empty() {
            return Ok(());
        }
        // Rasterize with the same clip and row stride as export. Tiny-skia's
        // antialias coverage at an edge depends on the actual canvas bounds.
        // The frozen desktop is on the GPU, so reuse its CPU allocation.
        frame.width = self.clip.width as u32;
        frame.height = self.clip.height as u32;
        frame
            .pixels
            .truncate(frame.width as usize * frame.height as usize * 4);
        for area in regions {
            let width = (area.right - area.left) as usize * 4;
            for y in area.top..area.bottom {
                let local = self.offset(area.left, y);
                let src = underlay.row_slice(area.left as usize, y as usize, width, self.clip);
                frame.pixels[local..local + width].copy_from_slice(src);
            }
        }
        let clip_size = (self.clip.width as u32, self.clip.height as u32);
        if self.over.is_empty() {
            draw_mark_preview_bgra(
                frame,
                clip_size,
                &self.mark,
                self.label.as_ref(),
                self.selected,
            )
        } else {
            let active_overlays = self
                .over
                .iter()
                .zip(overlays)
                .filter(|(_, layer)| {
                    layer.bounds.as_ref().is_some_and(|bounds| {
                        regions.iter().any(|area| boxes_intersect(bounds, area))
                    })
                })
                .map(|(mark, layer)| (mark, layer.label.as_ref()));
            draw_mark_preview_with_overlays_bgra(
                frame,
                clip_size,
                &self.mark,
                self.label.as_ref(),
                active_overlays,
                self.selected,
            )
        }
    }
}

fn blit_opaque(dst: &mut CapturedImage, src: &CapturedImage, x: usize, y: usize) {
    let stride = src.width as usize * 4;
    for (dy, row) in src.pixels.chunks_exact(stride).enumerate() {
        let off = ((y + dy) * dst.width as usize + x) * 4;
        dst.pixels[off..off + stride].copy_from_slice(row);
    }
}

struct OverlaySurface {
    state: Rc<RefCell<OverlayState>>,
    monitor: usize,
    target: RefCell<PresentTarget>,
    masked: RefCell<Option<(u32, CapturedImage)>>,
    scratch: RefCell<Option<CapturedImage>>,
    backdrop: RefCell<Option<MarkBackdrop>>,
}
pub struct CaptureAndPinWindows {
    windows: Vec<(HWND, Box<OverlaySurface>)>,
    state: Rc<RefCell<OverlayState>>,
}

impl CaptureAndPinWindows {
    pub fn capture(graphics: Rc<D2dContext>, ignore: &[isize]) -> Result<Self> {
        Self::create(graphics, ignore, false)
    }
    pub fn passive_capture(graphics: Rc<D2dContext>, ignore: &[isize]) -> Result<Self> {
        Self::create(graphics, ignore, true)
    }
    fn create(graphics: Rc<D2dContext>, ignore: &[isize], passive: bool) -> Result<Self> {
        let had_menu = menu_active();
        let snapshots = window_snapshot(ignore)?;
        let mut images = Vec::new();
        for monitor in monitors()? {
            let image = capture_rect(monitor.bounds)?;
            images.push((monitor, Arc::new(image)));
        }
        let probe = UiaProbe::new()?;
        let state = Rc::new(RefCell::new(OverlayState {
            windows: Vec::new(),
            snapshots,
            monitors: images,
            selection: None,
            origin: None,
            cursor: Point::default(),
            shape: SelectionShape::default(),
            hierarchy: Vec::new(),
            default_level: 0,
            level: 0,
            window_trees: HashMap::new(),
            generation: 0,
            probe,
            events: Vec::new(),
            finished: false,
            longshot_on_release: false,
            had_menu,
            wake: None,
            passive,
            mask: 0x80000000,
            color_format: 0,
            smart: true,
            toolbar: CaptureToolbarConfig::default(),
            default_mosaic: MosaicSettings::default(),
            editing: CaptureEditor::default(),
            preview_epoch: 0,
            privacy: PrivacySession::default(),
        }));
        let mut result = Self {
            windows: Vec::new(),
            state,
        };
        unsafe {
            let previous = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let creation = (|| -> Result<()> {
                let instance = GetModuleHandleW(None)?;
                let class = WNDCLASSW {
                    style: CS_DBLCLKS,
                    lpfnWndProc: Some(overlay_proc),
                    hInstance: instance.into(),
                    hCursor: LoadCursorW(None, IDC_CROSS)?,
                    lpszClassName: w!("OrbmentCaptureOverlay"),
                    ..Default::default()
                };
                RegisterClassW(&class);
                let count = result.state.borrow().monitors.len();
                for index in 0..count {
                    let rect = result.state.borrow().monitors[index].0.bounds;
                    let ex = WS_EX_TOPMOST
                        | WS_EX_TOOLWINDOW
                        | if passive {
                            WS_EX_TRANSPARENT | WS_EX_NOACTIVATE
                        } else {
                            WINDOW_EX_STYLE(0)
                        };
                    let hwnd = CreateWindowExW(
                        ex,
                        w!("OrbmentCaptureOverlay"),
                        w!("Orbment"),
                        WS_POPUP,
                        rect.x as i32,
                        rect.y as i32,
                        rect.width as i32,
                        rect.height as i32,
                        None,
                        None,
                        Some(instance.into()),
                        None,
                    )?;
                    let target = match PresentTarget::new(
                        graphics.clone(),
                        hwnd,
                        rect.width as u32,
                        rect.height as u32,
                    ) {
                        Ok(v) => v,
                        Err(e) => {
                            let _ = DestroyWindow(hwnd);
                            return Err(e);
                        }
                    };
                    let surface = Box::new(OverlaySurface {
                        state: result.state.clone(),
                        monitor: index,
                        target: RefCell::new(target),
                        masked: RefCell::new(None),
                        scratch: RefCell::new(None),
                        backdrop: RefCell::new(None),
                    });
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, &*surface as *const _ as isize);
                    if let Err(e) = SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE) {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                        let _ = DestroyWindow(hwnd);
                        return Err(e.into());
                    }
                    result.state.borrow_mut().windows.push(hwnd.0 as isize);
                    result.windows.push((hwnd, surface));
                }
                for (hwnd, _) in &result.windows {
                    let _ = ShowWindow(*hwnd, if passive { SW_SHOWNOACTIVATE } else { SW_SHOW });
                    if !passive {
                        SetTimer(Some(*hwnd), 1, 16, None);
                    }
                    let _ = InvalidateRect(Some(*hwnd), None, false);
                }
                if !passive && let Some((hwnd, _)) = result.windows.first() {
                    let _ = SetForegroundWindow(*hwnd);
                }
                Ok(())
            })();
            SetThreadDpiAwarenessContext(previous);
            creation?;
        }
        Ok(result)
    }
    pub fn set_shape(&mut self, shape: SelectionShape) {
        self.state.borrow_mut().shape = shape;
    }
    pub(crate) fn select_for_longshot(&mut self) {
        let mut state = self.state.borrow_mut();
        state.shape = SelectionShape::Rectangle;
        state.longshot_on_release = true;
    }
    pub fn set_wake_hwnd(&mut self, hwnd: isize) {
        self.state.borrow_mut().wake = Some(hwnd);
    }
    pub(crate) fn set_privacy_ocr(&mut self, engine: crate::PrivacyReader) {
        self.state.borrow_mut().privacy.reader = engine;
    }
    pub fn configure(&mut self, config: &orbment_core::config::VisionScreenshotConfig) {
        let mut state = self.state.borrow_mut();
        state.mask = u32::from_str_radix(&config.unselected_mask_color, 16).unwrap_or(0x80000000);
        state.smart = config.select_mode.eq_ignore_ascii_case("Smart");
        let toolbar = CaptureToolbarConfig::from_config(&config.toolbar);
        if state.toolbar != toolbar {
            state.toolbar = toolbar;
            if !state.toolbar.has_more() {
                state.editing.more_open = false;
            }
            state.preview_epoch = state.preview_epoch.wrapping_add(1);
        }
    }
    pub fn configure_mark(&mut self, config: &orbment_core::config::VisionMarkConfig) {
        self.state.borrow_mut().configure_mark(config);
    }
    pub fn set_passive(&mut self, passive: bool) -> Result<()> {
        self.state.borrow_mut().passive = passive;
        for (hwnd, _) in &self.windows {
            unsafe {
                let mut style = GetWindowLongPtrW(*hwnd, GWL_EXSTYLE) as u32;
                if passive {
                    style |= WS_EX_TRANSPARENT.0 | WS_EX_NOACTIVATE.0;
                } else {
                    style &= !(WS_EX_TRANSPARENT.0 | WS_EX_NOACTIVATE.0);
                }
                SetWindowLongPtrW(*hwnd, GWL_EXSTYLE, style as isize);
                SetWindowPos(
                    *hwnd,
                    None,
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
                )?;
            }
        }
        Ok(())
    }
    pub fn preview(&mut self, rect: Rect) {
        let mut state = self.state.borrow_mut();
        state.selection = Some(rect);
        state.redraw();
    }
    pub fn had_active_menu(&self) -> bool {
        self.state.borrow().had_menu
    }
    pub fn finish_as_pin(&mut self) -> Result<bool> {
        let (windows, wake) = {
            let mut state = self.state.borrow_mut();
            if state.finished || state.passive {
                return Ok(false);
            }
            if let Some(origin) = state.origin {
                state.selection = Some(state.shape.constrain(origin, state.cursor));
            }
            if !state
                .selection
                .is_some_and(|r| r.width >= 1. && r.height >= 1.)
            {
                return Ok(false);
            }
            (state.finish(CaptureAction::Pin)?, state.wake)
        };
        hide_capture_windows(&windows, wake);
        Ok(true)
    }
    pub fn poll(&mut self) -> Vec<CaptureEvent> {
        std::mem::take(&mut self.state.borrow_mut().events)
    }
    pub fn finished(&self) -> bool {
        self.state.borrow().finished
    }
}
impl Drop for CaptureAndPinWindows {
    fn drop(&mut self) {
        {
            let mut state = self.state.borrow_mut();
            state.finished = true;
            state.cancel_privacy();
            state.windows.clear();
        }
        for (hwnd, _) in &self.windows {
            unsafe {
                let _ = KillTimer(Some(*hwnd), PRIVACY_NOTICE_TIMER_ID);
                SetWindowLongPtrW(*hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(*hwnd);
            }
        }
    }
}

impl OverlayState {
    fn configure_mark(&mut self, config: &orbment_core::config::VisionMarkConfig) {
        self.default_mosaic.apply_config(&config.mosaic);
        self.privacy.styles = config.privacy_masks.clone();
        self.editing.mosaic = self.default_mosaic;
    }
    fn redraw(&mut self) {
        self.invalidate_stale_privacy();
        self.preview_epoch = self.preview_epoch.wrapping_add(1);
        self.invalidate_windows();
    }
    fn current_privacy_snapshot(&self) -> Option<CapturePrivacySnapshot> {
        if self.finished
            || self.passive
            || self.editing.phase != CapturePhase::Editing
            || self.editing.drag.is_some()
            || self.editing.mark_drag.is_some()
            || !self.editing.points.is_empty()
            || self.editing.text.is_some()
        {
            return None;
        }
        let selection = self.selection?;
        Some(CapturePrivacySnapshot {
            selection,
            shape: PrivacyShapeKey::from(&self.shape),
            scene_revision: self.editing.scene.revision(),
        })
    }
    fn arm_privacy_notice_timer(&self) {
        if let Some(&hwnd) = self.windows.first() {
            unsafe {
                SetTimer(
                    Some(HWND(hwnd as *mut _)),
                    PRIVACY_NOTICE_TIMER_ID,
                    crate::PRIVACY_NOTICE_DURATION_MS,
                    None,
                );
            }
        }
    }
    fn kill_privacy_notice_timer(&self) {
        if let Some(&hwnd) = self.windows.first() {
            unsafe {
                let _ = KillTimer(Some(HWND(hwnd as *mut _)), PRIVACY_NOTICE_TIMER_ID);
            }
        }
    }
    fn cancel_privacy(&mut self) {
        self.kill_privacy_notice_timer();
        self.privacy.cancel();
    }
    fn invalidate_stale_privacy(&mut self) {
        if self.privacy.is_in_flight()
            && !self
                .current_privacy_snapshot()
                .is_some_and(|snapshot| self.privacy.is_active_for(&snapshot))
        {
            self.privacy.cancel();
        }
    }
    fn privacy_notice(&self) -> Option<PrivacyNotice> {
        if self.passive || self.editing.phase != CapturePhase::Editing {
            return None;
        }
        if self.editing.scene.preview_unmasked() {
            return Some(PrivacyNotice::Preview);
        }
        self.privacy
            .notice_for(self.current_privacy_snapshot().as_ref())
    }
    fn toggle_privacy(&mut self) {
        self.cancel_pointer();
        if self.privacy.is_in_flight() {
            self.cancel_privacy();
            return;
        }
        if self.editing.scene.toggle_privacy_preview() {
            self.privacy.clear_transient_notice();
            self.editing.tool =
                if self.editing.scene.preview_unmasked() || self.privacy.touch.size.0 == 0 {
                    None
                } else {
                    Some(ToolbarIcon::Privacy)
                };
            self.preview_epoch = self.preview_epoch.wrapping_add(1);
        } else if !self.exit_touchup() {
            self.request_privacy();
        }
    }

    fn request_privacy(&mut self) {
        if self.finished || self.passive || self.editing.phase != CapturePhase::Editing {
            return;
        }
        self.commit_mark_drag();
        self.commit_text();
        self.commit_mark();
        self.editing.more_open = false;
        let Some(snapshot) = self.current_privacy_snapshot() else {
            return;
        };
        if self.privacy.is_active_for(&snapshot) {
            return;
        }
        let Ok((image, rect)) = self.selection_image(false) else {
            self.privacy.cancel();
            self.privacy.set_notice(Some(PrivacyNotice::Failed));
            self.arm_privacy_notice_timer();
            self.redraw();
            return;
        };
        let offset = Point {
            x: rect.x - snapshot.selection.x,
            y: rect.y - snapshot.selection.y,
        };
        self.kill_privacy_notice_timer();
        let wake_hwnd = self.windows.first().copied().unwrap_or(0);
        if self
            .privacy
            .begin(snapshot, image, offset, wake_hwnd, PRIVACY_READY_MESSAGE)
            .is_err()
        {
            self.arm_privacy_notice_timer();
        }
        self.redraw();
    }
    fn exit_touchup(&mut self) -> bool {
        if self.editing.tool != Some(ToolbarIcon::Privacy) {
            return false;
        }
        self.editing.tool = None;
        self.editing.points.clear();
        self.privacy.end_touchup();
        self.kill_privacy_notice_timer();
        true
    }
    fn handle_privacy_ready(&mut self) {
        let mut redraw = false;
        for result in self.privacy.drain() {
            let current = self.current_privacy_snapshot();
            match self
                .privacy
                .accept(result, current.as_ref(), &mut self.editing.scene)
            {
                PrivacyApply::Ignored => {}
                PrivacyApply::Stale => {
                    self.kill_privacy_notice_timer();
                    redraw = true;
                }
                result
                @ (PrivacyApply::Applied(_) | PrivacyApply::Empty | PrivacyApply::Failed) => {
                    self.editing.tool = Some(ToolbarIcon::Privacy);
                    self.editing.scene.clear_selection();
                    if matches!(result, PrivacyApply::Applied(_)) {
                        self.privacy.set_notice(Some(PrivacyNotice::TouchUp));
                    }
                    self.arm_privacy_notice_timer();
                    redraw = true;
                }
            }
        }
        if redraw {
            self.redraw();
        }
    }
    fn handle_privacy_notice_timer(&mut self, hwnd: HWND) {
        unsafe {
            let _ = KillTimer(Some(hwnd), PRIVACY_NOTICE_TIMER_ID);
        }
        if self.privacy.clear_transient_notice() {
            self.redraw();
        }
    }
    fn invalidate_windows(&self) {
        for hwnd in &self.windows {
            unsafe {
                let _ = InvalidateRect(Some(HWND(*hwnd as *mut _)), None, false);
            }
        }
    }
    fn selection_rect(&self) -> Result<Rect> {
        self.selection
            .context("No capture selection")?
            .intersection(virtual_desktop())
            .context("Capture is outside the desktop")?
            .validate()
    }
    fn selection_image(&self, preview: bool) -> Result<(CapturedImage, Rect)> {
        let rect = self.selection_rect()?;
        let shaped = matches!(
            self.shape,
            SelectionShape::Rounded { .. } | SelectionShape::Polygon(_)
        );
        let mut image = CapturedImage {
            width: rect.width as u32,
            height: rect.height as u32,
            pixels: vec![0; rect.width as usize * rect.height as usize * 4],
        };
        for (monitor, source) in &self.monitors {
            if let Some(overlap) = rect.intersection(monitor.bounds) {
                let x0 = overlap.x as i32;
                let y0 = overlap.y as i32;
                let x1 = (overlap.x + overlap.width) as i32;
                let y1 = (overlap.y + overlap.height) as i32;
                if !shaped
                    && [
                        rect.x,
                        rect.y,
                        rect.width,
                        rect.height,
                        overlap.x,
                        overlap.y,
                        overlap.width,
                        overlap.height,
                        monitor.bounds.x,
                        monitor.bounds.y,
                    ]
                    .iter()
                    .all(|v| v.fract() == 0.)
                {
                    let src_x = (overlap.x - monitor.bounds.x) as usize;
                    let dst_x = (overlap.x - rect.x) as usize;
                    let copy_w = (x1 - x0).max(0) as usize;
                    let max_src_w = (source.width as usize).saturating_sub(src_x);
                    let max_dst_w = (image.width as usize).saturating_sub(dst_x);
                    let row_pixels = copy_w.min(max_src_w).min(max_dst_w);
                    if row_pixels > 0 {
                        let row_bytes = row_pixels * 4;
                        for y in y0..y1 {
                            let src_y = (y as f64 - monitor.bounds.y) as usize;
                            let dst_y = (y as f64 - rect.y) as usize;
                            if src_y >= source.height as usize || dst_y >= image.height as usize {
                                continue;
                            }
                            let src = (src_y * source.width as usize + src_x) * 4;
                            let dst = (dst_y * image.width as usize + dst_x) * 4;
                            image.pixels[dst..dst + row_bytes]
                                .copy_from_slice(&source.pixels[src..src + row_bytes]);
                        }
                    }
                } else {
                    for y in y0..y1 {
                        for x in x0..x1 {
                            let point = Point {
                                x: x as f64,
                                y: y as f64,
                            };
                            if !self.shape.includes(point, rect) {
                                continue;
                            }
                            let src = (((y as f64 - monitor.bounds.y) as usize)
                                * source.width as usize
                                + (x as f64 - monitor.bounds.x) as usize)
                                * 4;
                            let dst = (((y as f64 - rect.y) as usize) * image.width as usize
                                + (x as f64 - rect.x) as usize)
                                * 4;
                            if dst + 4 <= image.pixels.len() && src + 4 <= source.pixels.len() {
                                image.pixels[dst..dst + 4]
                                    .copy_from_slice(&source.pixels[src..src + 4]);
                            }
                        }
                    }
                }
            }
        }
        let scene = &self.editing.scene;
        let pending = if preview {
            self.pending_mark()
                .map(|(kind, style)| scene.pending_mark(kind, style))
        } else {
            None
        };
        let mut image = if scene.marks().is_empty() && pending.is_none() {
            image
        } else if preview {
            let selected = pending.as_ref().map(|mark| mark.id).or(scene.selected());
            scene.render_editor(
                &image,
                self.editing.text.as_ref(),
                pending.as_ref(),
                selected,
            )?
        } else {
            scene.render(&image)?
        };
        if preview {
            self.paint_mask_close(&mut image);
        }
        if shaped {
            // Annotation strokes must not fill the transparent corners of shaped captures.
            for y in 0..image.height {
                for x in 0..image.width {
                    if !self.shape.includes(
                        Point {
                            x: rect.x + x as f64,
                            y: rect.y + y as f64,
                        },
                        rect,
                    ) {
                        image.pixels[(y as usize * image.width as usize + x as usize) * 4..][..4]
                            .fill(0);
                    }
                }
            }
        }
        Ok((image, rect))
    }
    fn finish(&mut self, action: CaptureAction) -> Result<Vec<isize>> {
        self.cancel_privacy();
        self.commit_mark_drag();
        self.commit_text();
        self.commit_mark();
        self.editing.drag = None;
        self.editing.more_open = false;
        self.cancel_pointer();
        let event = if action == CaptureAction::Longshot {
            // The scroll session takes its own live first frame after the overlay closes.
            CaptureEvent::LongshotRegion(self.selection_rect()?)
        } else {
            let (image, rect) = self.selection_image(false)?;
            CaptureEvent::Selected {
                image,
                rect,
                action,
            }
        };
        SELECTION_HISTORY.remember(&event);
        self.events.push(event);
        self.finished = true;
        Ok(self.windows.clone())
    }
    fn sampled_color(&self) -> Option<[u8; 3]> {
        self.monitors
            .iter()
            .find_map(|(monitor, image)| sample_color(image, monitor.bounds, self.cursor))
    }
    fn finish_text(&mut self, kind: CaptureTextKind) -> Result<Vec<isize>> {
        self.cancel_privacy();
        let text = match kind {
            CaptureTextKind::Color => format_color(
                self.sampled_color()
                    .context("Capture pointer is outside the monitors")?,
                COLOR_FORMATS[self.color_format],
            ),
            CaptureTextKind::Coordinate => format_coordinate(self.cursor),
        };
        self.cancel_pointer();
        self.events.push(CaptureEvent::TextCopied { text, kind });
        self.finished = true;
        Ok(self.windows.clone())
    }
    fn cancel(&mut self) -> Vec<isize> {
        self.cancel_privacy();
        self.cancel_pointer();
        self.finished = true;
        self.events.push(CaptureEvent::Cancelled);
        self.windows.clone()
    }
    fn enter_editing(&mut self, desktop: Rect) {
        self.exit_touchup();
        self.cancel_privacy();
        if let Some(rect) = self.selection.and_then(|r| r.intersection(desktop))
            && rect.width >= 1.
            && rect.height >= 1.
        {
            self.selection = Some(ui_rect(
                rect.x.floor(),
                rect.y.floor(),
                rect.width.floor(),
                rect.height.floor(),
            ));
            self.editing.phase = CapturePhase::Editing;
            self.editing.manual_lock = None;
            self.editing.pending_click = None;
            self.editing.selecting_dragged = false;
            self.generation += 1;
            self.origin = None;
        }
    }
    fn restore_selection(&mut self, rect: Rect, desktop: Rect) -> bool {
        let Some(rect) = rect
            .intersection(desktop)
            .filter(|rect| rect.width >= 1. && rect.height >= 1.)
        else {
            return false;
        };
        self.editing = CaptureEditor::default();
        self.editing.mosaic = self.default_mosaic;
        self.shape = SelectionShape::Rectangle;
        self.selection = Some(rect);
        self.hierarchy.clear();
        self.default_level = 0;
        self.level = 0;
        self.enter_editing(desktop);
        true
    }
    fn begin_selection_press(&mut self, hwnd: HWND, point: Point) {
        self.cursor = point;
        self.editing.pending_click = None;
        self.editing.selecting_dragged = false;
        self.smart_hover(hwnd);
        self.origin = Some(point);
        if let SelectionShape::Polygon(points) = &mut self.shape {
            points.clear();
            points.push(point);
        }
    }
    fn begin_manual_drag(&mut self, origin: Point, point: Point) {
        self.editing.selecting_dragged = true;
        self.editing.pending_click = None;
        self.editing.manual_lock = None;
        self.selection = Some(self.shape.constrain(origin, point));
        if let SelectionShape::Polygon(points) = &mut self.shape {
            points.push(point);
        }
    }
    fn release_selection(&mut self, desktop: Rect) -> Option<CaptureAction> {
        self.release_selection_at(desktop, Instant::now())
    }
    fn release_selection_at(&mut self, desktop: Rect, now: Instant) -> Option<CaptureAction> {
        let origin = self.origin.take()?;
        let dragged = std::mem::take(&mut self.editing.selecting_dragged)
            || (origin.x - self.cursor.x).hypot(origin.y - self.cursor.y) > 3.;
        if dragged {
            self.editing.pending_click = None;
            self.editing.manual_lock = None;
            self.selection = Some(self.shape.constrain(origin, self.cursor));
        }
        if let SelectionShape::Polygon(points) = &self.shape
            && let Some(first) = points.first().copied()
            && points.len() > 2
        {
            let (mut min, mut max) = (first, first);
            for p in points {
                min.x = min.x.min(p.x);
                min.y = min.y.min(p.y);
                max.x = max.x.max(p.x);
                max.y = max.y.max(p.y);
            }
            self.selection = Some(Rect::from_points(min, max));
        } else if !dragged && self.smart {
            let locked = self.editing.manual_lock.is_some_and(|lock| {
                lock.hwnd == self.editing.probe_window && lock.rect.contains(origin)
            });
            let ready = locked
                || (self.editing.smart_resolved
                    && self.selection.is_some_and(|rect| rect.contains(origin)));
            if !ready {
                if let Some(hwnd) = self.editing.probe_window
                    && self.editing.probe_point == Some(origin)
                {
                    self.editing.pending_click = Some(PendingSmartClick {
                        point: origin,
                        generation: self.generation,
                        hwnd,
                        deadline: now + SMART_CLICK_WAIT,
                    });
                }
                return None;
            }
        }
        self.enter_editing(desktop);
        (self.longshot_on_release && self.editing.phase == CapturePhase::Editing)
            .then_some(CaptureAction::Longshot)
    }
    fn step_hierarchy(&mut self, backwards: bool) -> bool {
        let n = self.hierarchy.len();
        if self.editing.phase != CapturePhase::Selecting || n == 0 || self.origin.is_some() {
            return false;
        }
        self.editing.pending_click = None;
        self.level = if backwards {
            (self.level + n - 1) % n
        } else {
            (self.level + 1) % n
        };
        let rect = self.hierarchy[self.level];
        self.selection = Some(rect);
        self.editing.manual_lock = Some(ManualSelectionLock {
            hwnd: self.editing.probe_window,
            rect,
        });
        self.generation += 1;
        true
    }
    fn toggle_window_hierarchy(&mut self) {
        if self.origin.is_some() || self.hierarchy.is_empty() {
            return;
        }
        self.editing.pending_click = None;
        let last = self.hierarchy.len() - 1;
        if self.level == self.default_level
            && (self.level != last || self.editing.manual_lock.is_none())
        {
            self.level = last;
            let rect = self.hierarchy[last];
            self.selection = Some(rect);
            self.editing.manual_lock = Some(ManualSelectionLock {
                hwnd: self.editing.probe_window,
                rect,
            });
            self.generation += 1;
        } else {
            self.editing.manual_lock = None;
            let target = self.hierarchy[self.default_level];
            if self.default_level == last {
                self.editing.probe_point = None;
            } else if target.contains(self.cursor) {
                self.level = self.default_level;
                self.selection = Some(target);
            } else {
                self.editing.probe_point = None;
                if let Some(hwnd) = self.editing.probe_window
                    && let Some(hit) = self.cached_smart_hit(hwnd, self.cursor)
                {
                    self.set_hierarchy_with_default(hit.rectangles, hit.default_level);
                    self.editing.smart_resolved = true;
                } else {
                    self.selection = None;
                    self.hierarchy.clear();
                    self.default_level = 0;
                    self.level = 0;
                    self.editing.smart_resolved = false;
                }
            }
        }
    }
    fn expire_pending_click(&mut self, now: Instant) -> bool {
        if let Some(pending) = self.editing.pending_click
            && now >= pending.deadline
        {
            self.editing.pending_click = None;
            self.editing.probe_point = None;
            return true;
        }
        false
    }
    #[cfg(test)]
    fn key_down(
        &mut self,
        key: u16,
        control: bool,
        shift: bool,
        desktop: Rect,
        history: &SelectionHistory,
    ) -> Option<CaptureKey> {
        self.handle_key_down(
            key,
            KeyFlags {
                control,
                shift,
                ..Default::default()
            },
            desktop,
            history,
        )
    }
    fn handle_key_down(
        &mut self,
        key: u16,
        flags: KeyFlags,
        desktop: Rect,
        history: &SelectionHistory,
    ) -> Option<CaptureKey> {
        if self.editing.text.is_some() {
            return None;
        }
        let control = flags.control;
        let shift = flags.shift;
        let selecting = self.editing.phase == CapturePhase::Selecting;
        if matches!(key, 0x25..=0x28) {
            if self.editing.mark_drag.is_some() {
                return Some(CaptureKey::Handled);
            }
            if !selecting
                && self.editing.drag.is_none()
                && self.editing.points.is_empty()
                && self.editing.scene.selected_mark().is_some()
            {
                let step = if shift { 10. } else { 1. };
                let (dx, dy) = match key {
                    0x25 => (-step, 0.),
                    0x26 => (0., -step),
                    0x27 => (step, 0.),
                    _ => (0., step),
                };
                self.editing
                    .scene
                    .edit_selected(|mark| mark.translate(dx, dy));
                return Some(CaptureKey::Handled);
            }
            if self.origin.is_none()
                && self.editing.drag.is_none()
                && self.editing.points.is_empty()
                && let Some(previous) = self.selection
                && let Some(rect) = keyboard_selection(previous, key, control, shift, desktop)
            {
                if control && matches!(self.shape, SelectionShape::Polygon(_)) {
                    self.shape = SelectionShape::Rectangle;
                } else if let SelectionShape::Polygon(points) = &mut self.shape {
                    for point in points {
                        point.x += rect.x - previous.x;
                        point.y += rect.y - previous.y;
                    }
                }
                self.selection = Some(rect);
                self.enter_editing(desktop);
            }
            return Some(CaptureKey::Handled);
        }
        match key {
            key if selecting && key == VK_TAB.0 => {
                self.toggle_window_hierarchy();
            }
            key if !selecting && (key == VK_DELETE.0 || key == VK_BACK.0) => {
                self.cancel_pointer();
                self.editing.scene.delete_selected();
            }
            key if key == VK_ESCAPE.0 && self.editing.scene.preview_unmasked() => {
                self.toggle_privacy();
                return Some(CaptureKey::Handled);
            }
            key if key == VK_ESCAPE.0 && self.exit_touchup() => return Some(CaptureKey::Handled),
            key if key == VK_ESCAPE.0 => return Some(CaptureKey::Cancel),
            key if key == VK_RETURN.0 => {
                if selecting {
                    self.enter_editing(desktop);
                } else {
                    return Some(CaptureKey::Image(CaptureAction::Confirm));
                }
            }
            key if key == VK_F2.0 => return Some(CaptureKey::Image(CaptureAction::Pin)),
            0x4c if !control && !shift && !flags.alt => {
                if flags.repeat {
                    return None;
                }
                if selecting {
                    self.shape = SelectionShape::Rectangle;
                    self.longshot_on_release = true;
                } else {
                    return Some(CaptureKey::Image(CaptureAction::Longshot));
                }
            }
            0x43 if control => return Some(CaptureKey::Image(CaptureAction::Copy)),
            0x53 if control => {
                if shift && selecting {
                    return None;
                }
                return Some(CaptureKey::Image(if shift {
                    CaptureAction::QuickSave
                } else {
                    CaptureAction::Save
                }));
            }
            0x54 if control => return Some(CaptureKey::Image(CaptureAction::Pin)),
            0x5a if control => {
                self.cancel_pointer();
                self.editing.scene.undo();
            }
            0x59 if control => {
                self.cancel_pointer();
                self.editing.scene.redo();
            }
            0x43 | 0x46 if selecting && !control && (key == 0x46 || shift) => {
                self.color_format = (self.color_format + 1) % COLOR_FORMATS.len();
            }
            0x43 if selecting => return Some(CaptureKey::Text(CaptureTextKind::Color)),
            0x58 if selecting && !control => {
                return Some(CaptureKey::Text(CaptureTextKind::Coordinate));
            }
            key if selecting && !control && (key == 0x48 || key == VK_OEM_COMMA.0) => {
                if let Some(rect) = history.last() {
                    self.restore_selection(rect, desktop);
                }
            }
            _ => return None,
        }
        Some(CaptureKey::Handled)
    }
    fn commit_text(&mut self) {
        if let Some(editor) = self.editing.text.take() {
            self.editing
                .scene
                .apply_comment(editor.mark_id, editor.preview());
            self.editing.scene.commit_edit();
        }
    }
    fn edit_text_at(&mut self, point: Point) -> bool {
        if self.editing.tool == Some(ToolbarIcon::Eraser) {
            return false;
        }
        self.commit_mark_drag();
        self.commit_text();
        let local = self.mark_point(point);
        let editor = self
            .editing
            .scene
            .double_click_text(local, 8.)
            .or_else(|| self.editing.scene.double_click_comment(local, 8., true));
        let Some(editor) = editor else {
            return false;
        };
        if let Some(mark) = self.editing.scene.selected_mark() {
            self.editing.style = mark.style.clone();
        }
        self.editing.scene.begin_edit();
        self.editing.text = Some(editor);
        true
    }
    fn is_two_point_tool(tool: Option<ToolbarIcon>) -> bool {
        matches!(
            tool,
            Some(
                ToolbarIcon::Rectangle
                    | ToolbarIcon::Rounded
                    | ToolbarIcon::Circle
                    | ToolbarIcon::Arrow
                    | ToolbarIcon::Mosaic
                    | ToolbarIcon::Privacy
            )
        )
    }

    fn finish_pointer_edit(&mut self, point: Point) {
        self.drag_mark(point);
        self.commit_mark_drag();
        self.editing.drag = None;
        if !self.editing.points.is_empty() && Self::is_two_point_tool(self.editing.tool) {
            self.annotation_point(point);
        }
        self.commit_mark();
    }
    fn annotation_point(&mut self, point: Point) {
        let local = self.local_point(point);
        let points = &mut self.editing.points;
        if Self::is_two_point_tool(self.editing.tool) && points.len() >= 2 {
            points[1] = local;
        } else {
            points.push(local);
        }
    }

    fn local_rect_selection(&self, monitor: &Monitor) -> Option<Rect> {
        if self.editing.phase != CapturePhase::Editing
            || self.passive
            || matches!(
                self.shape,
                SelectionShape::Rounded { .. } | SelectionShape::Polygon(_)
            )
        {
            return None;
        }
        let r = self.selection?;
        let clip = ui_rect(
            r.x - monitor.bounds.x,
            r.y - monitor.bounds.y,
            r.width,
            r.height,
        );
        (clip.x >= 0.
            && clip.y >= 0.
            && clip.width >= 1.
            && clip.height >= 1.
            && clip.x + clip.width <= monitor.bounds.width
            && clip.y + clip.height <= monitor.bounds.height
            && [clip.x, clip.y, clip.width, clip.height]
                .iter()
                .all(|v| v.fract() == 0.))
        .then_some(clip)
    }

    fn mark_preview(&self, monitor: &Monitor) -> Result<Option<MarkPreview<'_>>> {
        let Some(clip) = self.local_rect_selection(monitor) else {
            return Ok(None);
        };
        let editor = &self.editing;
        let scene = &editor.scene;
        if scene.preview_unmasked() {
            return Ok(None);
        }
        let (mark, under, over, selected) = if let Some(text_editor) = &editor.text {
            let Some((top, under)) = scene.marks().split_last() else {
                return Ok(None);
            };
            if top.id != text_editor.mark_id || !top.supports_incremental_preview() {
                return Ok(None);
            }
            (
                resolve_mark(top, Some(text_editor)).into_owned(),
                under,
                &[][..],
                Some(top.id) == scene.selected(),
            )
        } else if editor.mark_drag.is_some() {
            let Some(selected_id) = scene.selected() else {
                return Ok(None);
            };
            let Some(index) = scene.marks().iter().position(|mark| mark.id == selected_id) else {
                return Ok(None);
            };
            let mark = &scene.marks()[index];
            let under = &scene.marks()[..index];
            let over = &scene.marks()[index + 1..];
            if !mark.supports_incremental_preview()
                || !over.iter().all(Mark::supports_preview_overlay)
            {
                return Ok(None);
            }
            (mark.clone(), under, over, true)
        } else if !editor.points.is_empty()
            && matches!(
                editor.tool,
                Some(
                    ToolbarIcon::Rectangle
                        | ToolbarIcon::Rounded
                        | ToolbarIcon::Circle
                        | ToolbarIcon::Arrow
                        | ToolbarIcon::Pen
                        | ToolbarIcon::Mosaic
                )
            )
        {
            let Some((kind, style)) = self.pending_mark() else {
                return Ok(None);
            };
            (
                scene.pending_mark(kind, style),
                scene.marks(),
                &[][..],
                true,
            )
        } else {
            return Ok(None);
        };
        let label = mark_label_bgra(&mark)?;
        Ok(Some(MarkPreview {
            mark,
            under,
            over,
            clip,
            label,
            selected,
        }))
    }

    fn pending_mark(&self) -> Option<(MarkKind, MarkStyle)> {
        let first = self.editing.points.first().copied()?;
        let last = self.editing.points.last().copied().unwrap_or(first);
        let bounds = Rect::from_points(first, last);
        let mut style = self.editing.style.clone();
        let kind = match self.editing.tool {
            Some(ToolbarIcon::Privacy) => return self.privacy.touchup_mark(first, last),
            Some(ToolbarIcon::Rectangle) => MarkKind::Rectangle { bounds },
            Some(ToolbarIcon::Circle) => MarkKind::Ellipse { bounds },
            Some(ToolbarIcon::Pen) => MarkKind::Brush {
                points: self.editing.points.clone(),
            },
            Some(ToolbarIcon::Arrow) => MarkKind::Arrow {
                points: vec![first, last],
                comment: None,
            },
            Some(ToolbarIcon::Mosaic) => MarkKind::Mosaic {
                bounds,
                mode: self.editing.mosaic.mode,
                strength: self.editing.mosaic.strength(),
            },
            Some(ToolbarIcon::Eraser) => {
                style.width = style.width.max(12.);
                MarkKind::Eraser {
                    points: self.editing.points.clone(),
                }
            }
            Some(ToolbarIcon::Rounded) => MarkKind::RoundedRectangle {
                bounds,
                radius: 12f64.min(bounds.width / 2.).min(bounds.height / 2.),
            },
            _ => return None,
        };
        Some((kind, style))
    }
    fn commit_mark(&mut self) {
        let manual =
            self.editing.tool == Some(ToolbarIcon::Privacy) && !self.editing.points.is_empty();
        if manual {
            self.privacy.clear_transient_notice();
        }
        let candidate = self.pending_mark().or_else(|| {
            if !manual {
                return None;
            }
            let sel = self.selection?;
            let first = *self.editing.points.first()?;
            let last = *self.editing.points.last()?;
            let point = Point {
                x: first.x + sel.x,
                y: first.y + sel.y,
            };
            let (monitor, image) = self
                .monitors
                .iter()
                .find(|(m, _)| m.bounds.contains(point))?;
            self.privacy.tap_pixels(
                first,
                last,
                image,
                Point {
                    x: monitor.bounds.x - sel.x,
                    y: monitor.bounds.y - sel.y,
                },
            )
        });
        if let Some((kind, style)) = candidate {
            self.editing.scene.begin_edit();
            if manual {
                self.editing.scene.add_privacy(kind, style);
                self.editing.scene.clear_selection();
            } else {
                self.editing.scene.add(kind, style);
            }
            self.editing.scene.commit_edit();
        } else if manual {
            self.privacy.set_notice(Some(PrivacyNotice::Miss));
            self.arm_privacy_notice_timer();
        }
        self.editing.points.clear();
    }
    fn mask_close(&self) -> Option<crate::canvas_mark::MaskClose> {
        if self.editing.mark_drag.is_some()
            || !self.editing.points.is_empty()
            || self.editing.tool == Some(ToolbarIcon::Eraser)
        {
            return None;
        }
        let area = self.selection?;
        let bounds = self.editing.scene.selected_mark()?.mosaic_box()?;
        crate::canvas_mark::MaskClose::place(bounds, area.width, area.height)
    }

    fn mask_close_hit(&self, p: Point) -> bool {
        self.mask_close()
            .is_some_and(|button| button.contains(self.mark_point(p)))
    }

    fn paint_mask_close(&self, image: &mut CapturedImage) {
        if let Some(button) = self.mask_close() {
            button.paint(&mut image.pixels, image.width, image.height);
        }
    }

    fn mark_point(&self, point: Point) -> Point {
        let rect = self.selection.unwrap_or_default();
        Point {
            x: point.x - rect.x,
            y: point.y - rect.y,
        }
    }
    fn mark_handle_at(&self, point: Point) -> Option<usize> {
        if self.editing.tool == Some(ToolbarIcon::Eraser) {
            return None;
        }
        self.editing
            .scene
            .selected_mark()?
            .handle_at(self.mark_point(point), 8.)
    }
    fn mark_cursor(&self, point: Point) -> Option<PCWSTR> {
        if self.editing.tool == Some(ToolbarIcon::Eraser) {
            return None;
        }
        if let Some(drag) = &self.editing.mark_drag {
            return Some(match drag {
                MarkDrag::Move { .. } => IDC_SIZEALL,
                MarkDrag::Handle {
                    active_handle,
                    original,
                    ..
                } => match original.kind {
                    MarkKind::Arrow { .. }
                    | MarkKind::Polyline { .. }
                    | MarkKind::Magnifier { .. }
                    | MarkKind::Sequence { .. } => IDC_SIZEALL,
                    _ => handle_cursor(*active_handle),
                },
            });
        }
        if let Some(handle) = self.mark_handle_at(point) {
            let mark = self.editing.scene.selected_mark()?;
            return Some(match mark.kind {
                MarkKind::Arrow { .. }
                | MarkKind::Polyline { .. }
                | MarkKind::Magnifier { .. }
                | MarkKind::Sequence { .. } => IDC_SIZEALL,
                _ => handle_cursor(handle),
            });
        }
        if self.selection.is_some_and(|rect| rect.contains(point))
            && self
                .editing
                .scene
                .hit_test_or_selected(self.mark_point(point), 8.)
                .is_some()
        {
            Some(IDC_SIZEALL)
        } else {
            None
        }
    }
    fn cursor_for(&self, point: Point) -> PCWSTR {
        if self.editing.phase == CapturePhase::Selecting {
            IDC_CROSS
        } else if self.editing.mark_drag.is_some()
            && let Some(cursor) = self.mark_cursor(point)
        {
            cursor
        } else if let Some(drag) = self.editing.drag {
            match drag {
                SelectionDrag::Move { .. } => IDC_SIZEALL,
                SelectionDrag::Resize { active_handle, .. } => handle_cursor(active_handle),
            }
        } else if self.tool_at(point).is_some()
            || self.more_toggle_at(point)
            || self.style_at(point).is_some()
            || self.mask_close_hit(point)
        {
            IDC_HAND
        } else if let Some(cursor) = self.mark_cursor(point) {
            cursor
        } else if let Some(handle) = self.handle_at(point) {
            handle_cursor(handle)
        } else if self.selection.is_some_and(|r| r.contains(point)) {
            match self.editing.tool {
                Some(ToolbarIcon::Text) => IDC_IBEAM,
                Some(_) => IDC_CROSS,
                None => IDC_SIZEALL,
            }
        } else {
            IDC_ARROW
        }
    }
    fn begin_mark_drag(&mut self, point: Point) -> bool {
        if self.editing.tool == Some(ToolbarIcon::Eraser) {
            self.editing.scene.clear_selection();
            return false;
        }
        let local = self.mark_point(point);
        let selected_handle = self.mark_handle_at(point);
        if selected_handle.is_none()
            && (!self.selection.is_some_and(|rect| rect.contains(point))
                || self.editing.scene.select(local, 8.).is_none())
        {
            self.editing.scene.clear_selection();
            return false;
        }
        let Some(mark) = self.editing.scene.selected_mark().cloned() else {
            return false;
        };
        let handle = selected_handle.or_else(|| mark.handle_at(local, 8.));
        let selected_mark = mark.clone();
        self.editing.sync_from_mark(&selected_mark);
        self.editing.mark_drag = Some(match handle {
            Some(handle) => MarkDrag::Handle {
                handle,
                active_handle: handle,
                origin: local,
                original: Box::new(mark),
            },
            None => MarkDrag::Move { last: local },
        });
        self.editing.scene.begin_edit();
        true
    }
    fn drag_mark(&mut self, point: Point) {
        let local = self.mark_point(point);
        match &mut self.editing.mark_drag {
            Some(MarkDrag::Move { last }) => {
                let (dx, dy) = (local.x - last.x, local.y - last.y);
                self.editing
                    .scene
                    .edit_selected(|mark| mark.translate(dx, dy));
                *last = local;
            }
            Some(MarkDrag::Handle {
                handle,
                active_handle,
                origin,
                original,
            }) => {
                let handle = *handle;
                let origin = *origin;
                let mut next_handle = handle;
                self.editing.scene.edit_selected(|mark| {
                    mark.clone_from(original);
                    if local == origin {
                        return;
                    }
                    let target = original
                        .control_points()
                        .get(handle)
                        .map_or(local, |anchor| Point {
                            x: anchor.x + local.x - origin.x,
                            y: anchor.y + local.y - origin.y,
                        });
                    next_handle = mark.resize_by_handle_tracking(handle, target);
                });
                *active_handle = next_handle;
            }
            None => {}
        }
    }
    fn drag_selection(&mut self, point: Point, desktop: Rect) {
        let Some(drag) = &mut self.editing.drag else {
            return;
        };
        let next = match *drag {
            SelectionDrag::Move { start, rect } => {
                let x = (rect.x + point.x - start.x).clamp(
                    desktop.x,
                    (desktop.x + desktop.width - rect.width).max(desktop.x),
                );
                let y = (rect.y + point.y - start.y).clamp(
                    desktop.y,
                    (desktop.y + desktop.height - rect.height).max(desktop.y),
                );
                if let Some(previous) = self.selection
                    && let SelectionShape::Polygon(points) = &mut self.shape
                {
                    for p in points {
                        p.x += x - previous.x;
                        p.y += y - previous.y;
                    }
                }
                ui_rect(x, y, rect.width, rect.height)
            }
            SelectionDrag::Resize {
                handle,
                ref mut active_handle,
                rect,
            } => {
                if matches!(self.shape, SelectionShape::Polygon(_)) {
                    self.shape = SelectionShape::Rectangle;
                }
                let (next, active) = resized_selection_with_handle(rect, handle, point, desktop);
                *active_handle = active;
                next
            }
        };
        self.selection = Some(next);
    }
    fn commit_mark_drag(&mut self) {
        if self.editing.mark_drag.take().is_some() {
            self.editing.scene.commit_edit();
        }
    }
    fn local_point(&self, point: Point) -> Point {
        let rect = self.selection.unwrap_or_default();
        Point {
            x: (point.x - rect.x).clamp(0., rect.width),
            y: (point.y - rect.y).clamp(0., rect.height),
        }
    }
    fn handles(&self) -> [Point; 8] {
        let r = self.selection.unwrap_or_default();
        [
            (0., 0.),
            (0.5, 0.),
            (1., 0.),
            (1., 0.5),
            (1., 1.),
            (0.5, 1.),
            (0., 1.),
            (0., 0.5),
        ]
        .map(|(x, y)| Point {
            x: r.x + r.width * x,
            y: r.y + r.height * y,
        })
    }
    fn scale_at(&self, point: Point) -> f64 {
        self.monitors
            .iter()
            .find(|(m, _)| m.bounds.contains(point))
            .map_or(1.25, |(m, _)| (f64::from(m.dpi) / 96.).max(1.25))
    }
    fn toolbar_monitor(&self) -> Option<&Monitor> {
        let rect = self.selection?;
        let anchor = Point {
            x: rect.x + rect.width - 1.,
            y: rect.y + rect.height - 1.,
        };
        self.monitors
            .iter()
            .find(|(m, _)| m.bounds.contains(anchor))
            .or_else(|| {
                self.monitors
                    .iter()
                    .find(|(m, _)| m.bounds.intersection(rect).is_some())
            })
            .map(|(m, _)| m)
    }
    fn ui_scale(&self) -> f64 {
        self.toolbar_monitor()
            .map_or(1.25, |m| (f64::from(m.dpi) / 96.).max(1.25))
    }
    fn handle_at(&self, point: Point) -> Option<usize> {
        self.handles()
            .iter()
            .enumerate()
            .map(|(index, p)| (index, (p.x - point.x).hypot(p.y - point.y), *p))
            .filter(|(_, distance, p)| *distance <= 9. * self.scale_at(*p))
            .min_by(|a, b| a.1.total_cmp(&b.1))
            .map(|(index, _, _)| index)
    }
    fn styles_visible(&self) -> bool {
        self.editing.tool.is_some() || self.editing.scene.selected_mark().is_some()
    }
    fn mosaic_controls_active(&self) -> bool {
        if let Some(mark) = self.editing.scene.selected_mark() {
            matches!(
                mark.kind,
                MarkKind::Mosaic { .. } | MarkKind::AutoMosaic { .. }
            )
        } else {
            self.editing.tool == Some(ToolbarIcon::Mosaic)
        }
    }
    fn toolbar_layout(&self) -> Option<CaptureToolbarLayout> {
        if self.editing.phase != CapturePhase::Editing {
            return None;
        }
        let rect = self.selection?;
        let monitor = self.toolbar_monitor()?.bounds;
        if monitor.width <= 0. || monitor.height <= 0. {
            return None;
        }
        let dpi_scale = self.ui_scale();
        let mut s = dpi_scale.min((monitor.width - 8.).max(1.) / 132.).max(0.25);
        let styles_visible = self.styles_visible();
        let mosaic_controls = self.mosaic_controls_active();
        let more_open = self.editing.more_open && self.toolbar.has_more();

        struct StackLayout {
            bar_w: f64,
            bar_h: f64,
            bar_items: Vec<(CaptureBarItem, Rect)>,
            bar_dividers: Vec<CaptureDivider>,
            more_w: f64,
            more_h: f64,
            more_items: Vec<(ToolbarIcon, Rect)>,
            more_dividers: Vec<CaptureDivider>,
            style_w: f64,
            style_h: f64,
            style_items: Vec<(usize, Rect)>,
            style_dividers: Vec<CaptureDivider>,
            mosaic_strength_rect: Option<Rect>,
            total_h: f64,
            max_stack_w: f64,
        }

        let measure_stack = |scale: f64, max_w: f64| {
            let (bar_w, bar_h, bar_items, bar_dividers) =
                layout_bar_items(&self.toolbar, scale, max_w);
            let (more_w, more_h, more_items, more_dividers) = if more_open {
                layout_more_items(&self.toolbar.more, scale, max_w)
            } else {
                (0., 0., Vec::new(), Vec::new())
            };
            let (style_w, style_h, style_items, style_dividers, mosaic_strength_rect) =
                if mosaic_controls {
                    let layout = layout_mosaic_style_items(scale, max_w);
                    (
                        layout.width,
                        layout.height,
                        layout.items,
                        layout.dividers,
                        Some(layout.strength_rect),
                    )
                } else {
                    let (w, h, items, dividers) = layout_style_items(scale, max_w);
                    (w, h, items, dividers, None)
                };
            let sub_gap = 6. * scale;
            let total_h = bar_h
                + if more_open { sub_gap + more_h } else { 0. }
                + if styles_visible {
                    sub_gap + style_h
                } else {
                    0.
                };
            let max_stack_w = bar_w
                .max(if more_open { more_w } else { 0. })
                .max(if styles_visible { style_w } else { 0. });
            StackLayout {
                bar_w,
                bar_h,
                bar_items,
                bar_dividers,
                more_w,
                more_h,
                more_items,
                more_dividers,
                style_w,
                style_h,
                style_items,
                style_dividers,
                mosaic_strength_rect,
                total_h,
                max_stack_w,
            }
        };

        let mut stack = {
            let mut attempt = 0;
            loop {
                let max_w = (monitor.width - 8. * s).max(1.);
                let stack = measure_stack(s, max_w);
                if stack.total_h + 8. * s <= monitor.height || s <= 0.25 || attempt >= 4 {
                    break stack;
                }
                s = (s * 0.95 * (monitor.height - 8. * s).max(1.) / stack.total_h).max(0.25);
                attempt += 1;
            }
        };

        let preferred_gap = 8. * s;
        let min_gap = 2. * s;
        let sub_gap = 6. * s;
        let margin = 4. * s;

        #[derive(Clone, Copy)]
        enum Placement {
            Below,
            Above,
            Right,
            Left,
            Inside,
        }

        let below_space = monitor.y + monitor.height - margin - (rect.y + rect.height);
        let above_space = rect.y - (monitor.y + margin);
        let right_space = monitor.x + monitor.width - margin - (rect.x + rect.width);
        let left_space = rect.x - (monitor.x + margin);

        let fit_side = |min_required_gap: f64, total_h: f64, max_stack_w: f64| {
            [
                (Placement::Below, below_space - total_h),
                (Placement::Above, above_space - total_h),
                (Placement::Right, right_space - max_stack_w),
                (Placement::Left, left_space - max_stack_w),
            ]
            .into_iter()
            .find_map(|(placement, available_gap)| {
                (available_gap >= min_required_gap)
                    .then_some((placement, available_gap.min(preferred_gap)))
            })
        };

        let (placement, gap) = fit_side(preferred_gap, stack.total_h, stack.max_stack_w)
            .or_else(|| fit_side(min_gap, stack.total_h, stack.max_stack_w))
            .or_else(|| {
                // Only wrap when all four sides are too tight. Prefer the wider
                // side so a narrow sliver can't turn the controls into a tower.
                let (side, space) = if right_space >= left_space {
                    (Placement::Right, right_space)
                } else {
                    (Placement::Left, left_space)
                };
                if space <= min_gap {
                    return None;
                }
                let wrapped = measure_stack(s, space - min_gap);
                let gap = (space - wrapped.max_stack_w).min(preferred_gap);
                if gap < min_gap || wrapped.total_h + 2. * margin > monitor.height {
                    return None;
                }
                stack = wrapped;
                Some((side, gap))
            })
            .unwrap_or((Placement::Inside, preferred_gap));

        let StackLayout {
            bar_w,
            bar_h,
            mut bar_items,
            mut bar_dividers,
            more_w,
            more_h,
            mut more_items,
            mut more_dividers,
            style_w,
            style_h,
            mut style_items,
            mut style_dividers,
            mut mosaic_strength_rect,
            total_h,
            ..
        } = stack;

        let clamp_x = |preferred: f64, width: f64| {
            preferred.clamp(
                monitor.x + margin,
                (monitor.x + monitor.width - width - margin).max(monitor.x + margin),
            )
        };
        let clamp_y = |preferred: f64, height: f64| {
            preferred.clamp(
                monitor.y + margin,
                (monitor.y + monitor.height - height - margin).max(monitor.y + margin),
            )
        };

        let (bar_x, bar_y, stack_downward) = match placement {
            Placement::Below => (
                clamp_x(rect.x + rect.width - bar_w, bar_w),
                rect.y + rect.height + gap,
                true,
            ),
            Placement::Above => (
                clamp_x(rect.x + rect.width - bar_w, bar_w),
                rect.y - gap - bar_h,
                false,
            ),
            Placement::Right => (
                rect.x + rect.width + gap,
                clamp_y(rect.y + rect.height - total_h, total_h),
                true,
            ),
            Placement::Left => (
                rect.x - gap - bar_w,
                clamp_y(rect.y + rect.height - total_h, total_h),
                true,
            ),
            Placement::Inside => (
                clamp_x(rect.x + rect.width - bar_w, bar_w),
                clamp_y(monitor.y + monitor.height - total_h - margin, total_h),
                true,
            ),
        };

        let bar = ui_rect(bar_x, bar_y, bar_w, bar_h);
        for (_, item_rect) in &mut bar_items {
            item_rect.x += bar.x;
            item_rect.y += bar.y;
        }
        for divider in &mut bar_dividers {
            divider.x += bar.x;
            divider.y0 += bar.y;
            divider.y1 += bar.y;
        }

        let mut next_y = if stack_downward {
            bar.y + bar.height + sub_gap
        } else {
            bar.y - sub_gap
        };

        let more = if more_open {
            let more_x = match placement {
                Placement::Right => bar.x,
                Placement::Left => rect.x - gap - more_w,
                _ => {
                    let anchor = bar_items
                        .iter()
                        .find_map(|&(item, r)| {
                            (item == CaptureBarItem::More).then_some(r.x + r.width / 2.)
                        })
                        .unwrap_or(bar.x + bar.width / 2.);
                    clamp_x(anchor - more_w / 2., more_w)
                }
            };
            let more_y = if stack_downward {
                let y = next_y;
                next_y += more_h + sub_gap;
                y
            } else {
                let y = next_y - more_h;
                next_y = y - sub_gap;
                y
            };
            let more_rect = ui_rect(more_x, more_y, more_w, more_h);
            for (_, item_rect) in &mut more_items {
                item_rect.x += more_rect.x;
                item_rect.y += more_rect.y;
            }
            for divider in &mut more_dividers {
                divider.x += more_rect.x;
                divider.y0 += more_rect.y;
                divider.y1 += more_rect.y;
            }
            Some(more_rect)
        } else {
            None
        };

        let style_x = match placement {
            Placement::Right => bar.x,
            Placement::Left => rect.x - gap - style_w,
            _ => clamp_x(bar.x, style_w),
        };
        let style_y = if stack_downward {
            next_y
        } else {
            next_y - style_h
        };
        let properties = ui_rect(style_x, style_y, style_w, style_h);
        for (_, item_rect) in &mut style_items {
            item_rect.x += properties.x;
            item_rect.y += properties.y;
        }
        for divider in &mut style_dividers {
            divider.x += properties.x;
            divider.y0 += properties.y;
            divider.y1 += properties.y;
        }
        if let Some(value_rect) = &mut mosaic_strength_rect {
            value_rect.x += properties.x;
            value_rect.y += properties.y;
        }

        Some(CaptureToolbarLayout {
            scale: s,
            bar,
            bar_items,
            bar_dividers,
            more,
            more_items,
            more_dividers,
            properties,
            style_items,
            style_dividers,
            mosaic_controls,
            mosaic_strength_rect,
        })
    }
    #[cfg(test)]
    fn toolbar(&self) -> Option<(Rect, Rect)> {
        let layout = self.toolbar_layout()?;
        Some((layout.bar, layout.properties))
    }
    #[cfg(test)]
    fn tool_rect_for(&self, tool: ToolbarIcon) -> Option<Rect> {
        self.toolbar_layout()?.tool_rect(tool)
    }
    #[cfg(test)]
    fn more_toggle_rect(&self) -> Option<Rect> {
        self.toolbar_layout()?.more_toggle_rect()
    }
    #[cfg(test)]
    fn style_rect(&self, _bar: Rect, index: usize) -> Rect {
        self.toolbar_layout()
            .and_then(|layout| {
                layout
                    .style_items
                    .iter()
                    .find_map(|&(i, rect)| (i == index).then_some(rect))
            })
            .unwrap_or_default()
    }
    fn tool_at(&self, point: Point) -> Option<ToolbarIcon> {
        self.toolbar_layout()?.tool_at(point)
    }
    fn more_toggle_at(&self, point: Point) -> bool {
        self.toolbar_layout()
            .and_then(|layout| layout.more_toggle_rect())
            .is_some_and(|rect| rect.contains(point))
    }
    fn style_at(&self, point: Point) -> Option<usize> {
        if !self.styles_visible() {
            return None;
        }
        self.toolbar_layout()?.style_at(point)
    }
    fn capture_item_tooltip(&self, item: CaptureBarItem) -> String {
        match item {
            CaptureBarItem::More => {
                if let Some(tool) = self
                    .editing
                    .tool
                    .filter(|&tool| self.toolbar.is_more_annotation(tool))
                {
                    format!("更多工具 · 当前：{}", more_tool_label(tool))
                } else if self.toolbar.more.is_empty() {
                    "更多工具".into()
                } else {
                    let names = self
                        .toolbar
                        .more
                        .iter()
                        .map(|&tool| more_tool_label(tool))
                        .collect::<Vec<_>>()
                        .join(" / ");
                    format!("更多工具 ({names})")
                }
            }
            CaptureBarItem::Tool(tool) => match tool {
                ToolbarIcon::Privacy if self.privacy.is_in_flight() => "取消识别".into(),
                ToolbarIcon::Privacy => self.editing.scene.privacy_label().into(),
                ToolbarIcon::Ocr => "文字识别 (OCR)".into(),
                ToolbarIcon::Copy => "复制并完成 (Enter / Ctrl+C)".into(),
                ToolbarIcon::Cancel => "取消 (Esc)".into(),
                _ => tool.title().into(),
            },
        }
    }
    fn apply_mosaic_style(&mut self, index: usize) {
        let mut update_kind = false;
        let mut update_color = false;
        match index {
            0..=6 => {
                self.editing.mosaic.mode = MosaicMode::ALL[index];
                update_kind = true;
            }
            7 => {
                update_kind = self.editing.mosaic.step(-1);
            }
            8 => {
                update_kind = self.editing.mosaic.step(1);
            }
            9..=15 => {
                self.editing.style.argb = COLORS[index - 9];
                update_color = true;
            }
            _ => {}
        }
        if update_kind || update_color {
            let mode = self.editing.mosaic.mode;
            let strength = self.editing.mosaic.strength();
            let argb = self.editing.style.argb;
            self.editing.scene.begin_edit();
            self.editing.scene.edit_selected(|mark| {
                if update_color {
                    mark.style.argb = argb;
                }
                if update_kind {
                    match &mut mark.kind {
                        MarkKind::Mosaic {
                            mode: current_mode,
                            strength: current_strength,
                            ..
                        }
                        | MarkKind::AutoMosaic {
                            mode: current_mode,
                            strength: current_strength,
                            ..
                        } => {
                            *current_mode = mode;
                            *current_strength = strength;
                        }
                        _ => {}
                    }
                }
            });
            self.editing.scene.commit_edit();
        }
    }
    fn apply_style(&mut self, index: usize) {
        if self.mosaic_controls_active() {
            self.apply_mosaic_style(index);
            return;
        }
        match index {
            0..=2 => {
                self.editing.tool = Some(
                    [
                        ToolbarIcon::Rectangle,
                        ToolbarIcon::Rounded,
                        ToolbarIcon::Circle,
                    ][index],
                )
            }
            3 => self.editing.style.fill = !self.editing.style.fill,
            4..=8 => {
                self.editing.style.width = WIDTHS[index - 4];
                self.editing.style.font.size = WIDTHS[index - 4];
            }
            9..=15 => self.editing.style.argb = COLORS[index - 9],
            _ => {}
        }
        if (3..=15).contains(&index) {
            let style = self.editing.style.clone();
            self.editing.scene.begin_edit();
            self.editing.scene.edit_selected(|mark| mark.style = style);
            self.editing.scene.commit_edit();
        }
    }
    fn press_control(&mut self, point: Point) -> bool {
        let Some(layout) = self.toolbar_layout() else {
            return false;
        };
        let inside_bar = layout.bar.contains(point);
        let inside_more = layout.more.is_some_and(|rect| rect.contains(point));
        let inside_style = self.styles_visible() && layout.properties.contains(point);
        if !(inside_bar || inside_more || inside_style) {
            self.editing.more_open = false;
            return false;
        }
        self.editing.pressed_more = layout
            .more_toggle_rect()
            .is_some_and(|rect| rect.contains(point));
        self.editing.pressed_tool = layout.tool_at(point);
        self.editing.pressed_style = self
            .styles_visible()
            .then(|| layout.style_at(point))
            .flatten();
        self.editing.pressing_controls = true;
        true
    }
    fn release_control(&mut self, point: Point) -> (bool, Option<ToolbarIcon>) {
        let pressed = std::mem::take(&mut self.editing.pressing_controls);
        let pressed_more = std::mem::take(&mut self.editing.pressed_more);
        let tool = self.editing.pressed_tool.take();
        let style = self.editing.pressed_style.take();
        if !pressed {
            return (false, None);
        }
        if pressed_more {
            if self.more_toggle_at(point) {
                self.editing.more_open = !self.editing.more_open;
            }
            return (true, None);
        }
        if let Some(tool) = tool.filter(|tool| self.tool_at(point) == Some(*tool)) {
            self.editing.more_open = false;
            if tool.annotation() {
                self.exit_touchup();
                self.cancel_privacy();
                let next = (self.editing.tool != Some(tool)).then_some(tool);
                self.editing.tool = next;
                if next == Some(ToolbarIcon::Mosaic)
                    && !self.editing.scene.selected_mark().is_some_and(|mark| {
                        matches!(
                            mark.kind,
                            MarkKind::Mosaic { .. } | MarkKind::AutoMosaic { .. }
                        )
                    })
                {
                    self.editing.scene.clear_selection();
                }
            } else if tool == ToolbarIcon::Undo {
                self.cancel_pointer();
                self.editing.scene.undo();
            } else if tool == ToolbarIcon::Privacy {
                self.toggle_privacy();
            } else {
                return (true, Some(tool));
            }
        } else if let Some(index) = style.filter(|index| self.style_at(point) == Some(*index)) {
            self.editing.more_open = false;
            self.apply_style(index);
        }
        (true, None)
    }
    fn cancel_pointer(&mut self) {
        self.origin = None;
        self.editing.selecting_dragged = false;
        self.editing.pending_click = None;
        if let Some(drag) = self.editing.drag.take() {
            match drag {
                SelectionDrag::Move { rect, .. } => {
                    if let Some(current) = self.selection
                        && let SelectionShape::Polygon(points) = &mut self.shape
                    {
                        for p in points {
                            p.x += rect.x - current.x;
                            p.y += rect.y - current.y;
                        }
                    }
                    self.selection = Some(rect);
                }
                SelectionDrag::Resize { rect, .. } => {
                    self.selection = Some(rect);
                }
            }
        }
        if self.editing.mark_drag.take().is_some() {
            self.editing.scene.cancel_edit();
        }
        self.editing.points.clear();
        self.editing.pressed_tool = None;
        self.editing.pressed_style = None;
        self.editing.pressed_more = false;
        self.editing.pressing_controls = false;
    }
    fn cached_smart_hit(&self, hwnd: isize, point: Point) -> Option<QueryHit> {
        let tree = self.window_trees.get(&hwnd)?;
        let hit = tree.query_cached(point);
        let usable = (hit.complete && hit.rectangles.len() > 1) || hit.hit_list_item;
        usable.then_some(hit)
    }
    fn smart_hover(&mut self, hwnd: HWND) -> bool {
        if !self.smart
            || self.origin.is_some()
            || self.editing.pending_click.is_some()
            || self.editing.phase != CapturePhase::Selecting
            || self.editing.probe_point == Some(self.cursor)
        {
            return false;
        }
        let previous = self.selection;
        let point = self.cursor;
        let window = self
            .snapshots
            .iter()
            .find(|w| w.bounds.contains(point))
            .cloned();
        if let Some(lock) = self.editing.manual_lock {
            if lock.hwnd == window.as_ref().map(|w| w.hwnd) && lock.rect.contains(point) {
                self.editing.probe_point = Some(point);
                return false;
            }
            self.editing.manual_lock = None;
        }
        self.editing.probe_point = Some(point);
        self.generation += 1;
        let Some(window) = window else {
            self.editing.probe_window = None;
            self.editing.smart_resolved = false;
            self.selection = None;
            self.hierarchy.clear();
            self.default_level = 0;
            self.level = 0;
            return previous != self.selection;
        };
        let switched = self.editing.probe_window != Some(window.hwnd);
        self.editing.probe_window = Some(window.hwnd);
        if let Some(hit) = self.cached_smart_hit(window.hwnd, point) {
            self.set_hierarchy_with_default(hit.rectangles, hit.default_level);
            self.editing.smart_resolved = true;
            if !hit.complete {
                self.probe.submit(ProbeRequest {
                    hwnd: window.hwnd,
                    point,
                    bounds: window.bounds,
                    generation: self.generation,
                    wake: hwnd.0 as isize,
                });
            }
            return previous != self.selection;
        }
        if switched {
            self.set_hierarchy(vec![window.bounds]);
            self.editing.smart_resolved = false;
        } else if let Some(current) = self.selection {
            if !current.contains(point) {
                self.selection = None;
                self.hierarchy.clear();
                self.default_level = 0;
                self.level = 0;
                self.editing.smart_resolved = false;
            } else if current == window.bounds {
                self.editing.smart_resolved = false;
            }
        } else {
            self.editing.smart_resolved = false;
        }
        self.probe.submit(ProbeRequest {
            hwnd: window.hwnd,
            point,
            bounds: window.bounds,
            generation: self.generation,
            wake: hwnd.0 as isize,
        });
        previous != self.selection
    }
    #[cfg(test)]
    fn apply_probe_result(&mut self, result: ProbeResult) -> bool {
        self.apply_probe_result_inner(result).0
    }
    fn handle_probe_result(
        &mut self,
        result: ProbeResult,
        desktop: Rect,
    ) -> (bool, Option<CaptureAction>) {
        let hwnd = result.hwnd;
        let point = result.point;
        let generation = result.generation;
        self.expire_pending_click(Instant::now());
        let (mut changed, accepted) = self.apply_probe_result_inner(result);
        if accepted
            && let Some(pending) = self.editing.pending_click
            && pending.hwnd == hwnd
            && pending.point == point
            && pending.generation == generation
        {
            self.editing.pending_click = None;
            if self.selection.is_some_and(|rect| rect.contains(point)) {
                self.enter_editing(desktop);
                if self.editing.phase == CapturePhase::Editing {
                    changed = true;
                    if self.longshot_on_release {
                        return (changed, Some(CaptureAction::Longshot));
                    }
                }
            }
        }
        (changed, None)
    }
    fn apply_probe_result_inner(&mut self, result: ProbeResult) -> (bool, bool) {
        if result.generation != self.generation
            || self.editing.probe_window != Some(result.hwnd)
            || self.editing.phase != CapturePhase::Selecting
            || self.editing.manual_lock.is_some()
            || self.editing.selecting_dragged
        {
            return (false, false);
        }
        let point_matches = if let Some(pending) = self.editing.pending_click {
            pending.generation == result.generation
                && pending.hwnd == result.hwnd
                && pending.point == result.point
        } else if let Some(origin) = self.origin {
            result.point == origin
                && (self.cursor.x - origin.x).hypot(self.cursor.y - origin.y) <= 3.
        } else {
            result.point == self.cursor
        };
        if !point_matches {
            return (false, false);
        }
        if !result.valid {
            self.snapshots.retain(|window| window.hwnd != result.hwnd);
            self.window_trees.remove(&result.hwnd);
            let changed = self.selection.take().is_some();
            self.hierarchy.clear();
            self.default_level = 0;
            self.level = 0;
            self.editing.probe_point = None;
            self.editing.probe_window = None;
            self.editing.manual_lock = None;
            self.editing.pending_click = None;
            self.editing.smart_resolved = false;
            return (changed, false);
        }
        if !self
            .snapshots
            .iter()
            .any(|window| window.hwnd == result.hwnd)
        {
            return (false, false);
        }
        if let Some(tree) = result.tree {
            self.window_trees.insert(result.hwnd, tree);
        }
        let previous = self.selection;
        let saved_cursor = self.cursor;
        self.cursor = result.point;
        self.set_hierarchy_with_default(result.rectangles, result.default_level);
        self.cursor = saved_cursor;
        self.editing.smart_resolved = true;
        (previous != self.selection, true)
    }
    fn set_hierarchy(&mut self, candidates: Vec<Rect>) {
        self.set_hierarchy_with_default(candidates, 0);
    }
    fn set_hierarchy_with_default(&mut self, candidates: Vec<Rect>, preferred_level: usize) {
        let preferred_rect = candidates.get(preferred_level).copied();
        let mut filtered = Vec::with_capacity(candidates.len() + 1);
        for rect in candidates {
            if rect.width >= 12.
                && rect.height >= 12.
                && rect.contains(self.cursor)
                && filtered.last() != Some(&rect)
            {
                filtered.push(rect);
            }
        }
        if let Some(window) = self
            .snapshots
            .iter()
            .find(|window| Some(window.hwnd) == self.editing.probe_window)
            && filtered.last() != Some(&window.bounds)
        {
            filtered.push(window.bounds);
        }
        let default_level = preferred_rect
            .and_then(|target| filtered.iter().position(|rect| *rect == target))
            .unwrap_or(0);
        self.hierarchy = filtered;
        self.default_level = default_level;
        self.level = default_level;
        self.selection = self.hierarchy.get(default_level).copied();
    }
    fn longshot_hint_text(&self) -> Option<&'static str> {
        (!self.passive && self.editing.phase == CapturePhase::Selecting && self.longshot_on_release)
            .then_some(LONGSHOT_SELECT_HINT)
    }
    fn paint_longshot_hint(
        &self,
        image: &mut CapturedImage,
        monitor: Rect,
        scale: f64,
    ) -> Result<()> {
        let Some(label) = self.longshot_hint_text() else {
            return Ok(());
        };
        let text = render_ui_text(label, 14. * scale, true, CAPTURE_TEXT_PRIMARY)?;
        let icon_scale = 0.68 * scale;
        let icon_w = 24. * icon_scale;
        let icon_gap = 6. * scale;
        let pad_x = 12. * scale;
        let width = pad_x * 2. + icon_w + icon_gap + f64::from(text.width());
        let height = (f64::from(text.height()) + 14. * scale).max(34. * scale);
        let x = ((monitor.width - width) / 2.).clamp(
            4. * scale,
            (monitor.width - width - 4. * scale).max(4. * scale),
        );
        let y = 16. * scale;
        if let Some(bounds) = local_canvas_bounds(
            &[ui_rect(x, y, width, height)],
            ui_rect(0., 0., monitor.width, monitor.height),
            4. * scale,
        ) {
            let mut badge = UiCanvas::new(bounds.width as u32, bounds.height as u32)?;
            let capsule = ui_rect(x - bounds.x, y - bounds.y, width, height);
            badge.capture_badge(capsule, scale, CAPTURE_ACCENT, 1.25);
            badge.icon_scaled(
                ToolbarIcon::Longshot,
                capsule.x + pad_x,
                capsule.y + (capsule.height - icon_w) / 2.,
                icon_scale,
                CAPTURE_ACCENT,
            );
            badge.pixmap(
                &text,
                capsule.x + pad_x + icon_w + icon_gap,
                capsule.y + (capsule.height - f64::from(text.height())) / 2.,
            );
            composite_image(image, &badge.image(), bounds.x as i32, bounds.y as i32);
        }
        Ok(())
    }
    fn paint_controls(&self, image: &mut CapturedImage, monitor: Rect) -> Result<()> {
        self.paint_controls_cached(image, monitor, None)
    }

    fn paint_controls_cached(
        &self,
        image: &mut CapturedImage,
        monitor: Rect,
        mut sprites: Option<&mut Vec<ControlSprite>>,
    ) -> Result<()> {
        let scale = self.scale_at(Point {
            x: monitor.x,
            y: monitor.y,
        });
        if let Some(rect) = self.selection {
            let cached = sprites.as_ref().is_some_and(|items| !items.is_empty());
            let origin = if cached { rect } else { monitor };
            let local = ui_rect(
                rect.x - origin.x,
                rect.y - origin.y,
                rect.width,
                rect.height,
            );
            let editing = self.editing.phase == CapturePhase::Editing;
            let stroke = (if editing { 2.0 } else { 2.5 }) * scale;
            let half = stroke / 2.;
            for edge in [
                ui_rect(local.x - half, local.y - half, local.width + stroke, stroke),
                ui_rect(
                    local.x - half,
                    local.y + local.height - half,
                    local.width + stroke,
                    stroke,
                ),
                ui_rect(
                    local.x - half,
                    local.y + half,
                    stroke,
                    (local.height - stroke).max(0.),
                ),
                ui_rect(
                    local.x + local.width - half,
                    local.y + half,
                    stroke,
                    (local.height - stroke).max(0.),
                ),
            ] {
                fill_ui_rect(image, edge, CAPTURE_ACCENT);
            }
            if editing {
                let diameter = (14. * scale).ceil() as u32;
                let center = f64::from(diameter) / 2.;
                let mut handle = UiCanvas::new(diameter, diameter)?;
                handle.circle(center, center, 4.8 * scale, CAPTURE_ACCENT, None);
                handle.circle(
                    center,
                    center,
                    4.8 * scale,
                    CAPTURE_PANEL_BG,
                    Some((1.6 * scale) as f32),
                );
                let handle = handle.image();
                // Round in monitor space even on a cropped surface: half pixels round away from zero.
                for point in self.handles() {
                    composite_image(
                        image,
                        &handle,
                        (point.x - monitor.x - center).round() as i32
                            - (origin.x - monitor.x) as i32,
                        (point.y - monitor.y - center).round() as i32
                            - (origin.y - monitor.y) as i32,
                    );
                }
            }
            if let Some(editor) = &self.editing.text
                && let Some(mark) = self.editing.scene.mark(editor.mark_id)
                && let MarkKind::Text { position, .. } = &mark.kind
            {
                let x = local.x + position.x + 3.;
                let y = local.y + position.y + 3.;
                fill_ui_rect(
                    image,
                    ui_rect(x, y, 1.5, mark.style.font.size),
                    CAPTURE_ACCENT,
                );
            }
            // During an annotation drag the pointer is captured. The badge and
            // toolbar stay fixed until release or a non-pointer state change.
            if let Some(existing) = sprites.as_ref().filter(|items| !items.is_empty()) {
                for item in existing.iter() {
                    item.paint(
                        image,
                        (origin.x - monitor.x) as i32,
                        (origin.y - monitor.y) as i32,
                    );
                }
                return Ok(());
            }
            let suppress_hover = sprites.is_some() && self.editing.text.is_none();
            let mut paint_sprite = |pixels: CapturedImage, x: i32, y: i32| {
                let item = ControlSprite { pixels, x, y };
                item.paint(image, 0, 0);
                if let Some(items) = &mut sprites {
                    items.push(item);
                }
            };
            let toolbar_layout = (!self.passive)
                .then(|| self.toolbar_layout())
                .flatten()
                .filter(|layout| layout.bar.intersection(monitor).is_some());

            let size_label = format!("{} × {} px", rect.width as u32, rect.height as u32);
            let coord_label = format!("({}, {})", rect.x as i32, rect.y as i32);
            let size_text = render_ui_text(&size_label, 13.5 * scale, true, CAPTURE_TEXT_PRIMARY)?;
            let coord_text =
                render_ui_text(&coord_label, 12.5 * scale, false, CAPTURE_TEXT_SECONDARY)?;
            let dot_area = 12. * scale;
            let text_gap = 7. * scale;
            let pad_x = 10. * scale;
            let width = pad_x * 2.
                + dot_area
                + f64::from(size_text.width())
                + text_gap
                + f64::from(coord_text.width());
            let height = (f64::from(size_text.height().max(coord_text.height())) + 12. * scale)
                .max(30. * scale);
            let x = local.x.clamp(
                4. * scale,
                (monitor.width - width - 4. * scale).max(4. * scale),
            );
            let above_y = local.y - height - 6. * scale;
            let inside_y = local.y + 8. * scale;
            let mut y = if above_y >= 4. * scale {
                above_y
            } else {
                inside_y
            };
            if let Some(layout) = &toolbar_layout {
                let badge_global = ui_rect(monitor.x + x, monitor.y + y, width, height);
                let collides = |candidate: Rect| {
                    candidate.intersection(layout.bar).is_some()
                        || layout
                            .more
                            .is_some_and(|m| candidate.intersection(m).is_some())
                        || (self.styles_visible()
                            && candidate.intersection(layout.properties).is_some())
                };
                if collides(badge_global) {
                    let alt_inside = ui_rect(monitor.x + x, monitor.y + inside_y, width, height);
                    let below_y = local.y + local.height + 6. * scale;
                    let alt_below = ui_rect(monitor.x + x, monitor.y + below_y, width, height);
                    if inside_y + height + 4. * scale <= monitor.height && !collides(alt_inside) {
                        y = inside_y;
                    } else if below_y + height + 4. * scale <= monitor.height
                        && !collides(alt_below)
                    {
                        y = below_y;
                    }
                }
            }
            if rect.intersection(monitor).is_some()
                && let Some(bounds) = local_canvas_bounds(
                    &[ui_rect(x, y, width, height)],
                    ui_rect(0., 0., monitor.width, monitor.height),
                    4. * scale,
                )
            {
                let mut badge = UiCanvas::new(bounds.width as u32, bounds.height as u32)?;
                let capsule = ui_rect(x - bounds.x, y - bounds.y, width, height);
                badge.capture_badge(capsule, scale, CAPTURE_BORDER, 1.0);
                badge.circle(
                    capsule.x + pad_x + 3. * scale,
                    capsule.y + capsule.height / 2.,
                    3. * scale,
                    CAPTURE_ACCENT,
                    None,
                );
                let size_x = capsule.x + pad_x + dot_area;
                badge.pixmap(
                    &size_text,
                    size_x,
                    capsule.y + (capsule.height - f64::from(size_text.height())) / 2.,
                );
                badge.pixmap(
                    &coord_text,
                    size_x + f64::from(size_text.width()) + text_gap,
                    capsule.y + (capsule.height - f64::from(coord_text.height())) / 2.,
                );
                paint_sprite(badge.image(), bounds.x as i32, bounds.y as i32);
            }
            if let Some(layout) = toolbar_layout {
                let scale = layout.scale;
                let mut stack_top = layout.bar.y;
                let mut stack_bottom = layout.bar.y + layout.bar.height;
                if let Some(more) = layout.more {
                    stack_top = stack_top.min(more.y);
                    stack_bottom = stack_bottom.max(more.y + more.height);
                }
                if self.styles_visible() {
                    stack_top = stack_top.min(layout.properties.y);
                    stack_bottom = stack_bottom.max(layout.properties.y + layout.properties.height);
                }
                let tooltip = if !suppress_hover
                    && let Some((item, button_rect)) = layout.hovered_item(self.cursor)
                {
                    let text = render_ui_text(
                        &self.capture_item_tooltip(item),
                        13.5 * scale,
                        true,
                        CAPTURE_TEXT_PRIMARY,
                    )?;
                    let bounds = capture_tooltip_bounds(
                        &text,
                        button_rect,
                        stack_top,
                        stack_bottom,
                        scale,
                        monitor,
                    );
                    Some((text, bounds))
                } else {
                    None
                };
                let mut parts = vec![layout.bar];
                if let Some(more) = layout.more {
                    parts.push(more);
                }
                if self.styles_visible() {
                    parts.push(layout.properties);
                }
                if let Some((_, bounds)) = &tooltip {
                    parts.push(*bounds);
                }
                let bounds = local_canvas_bounds(&parts, monitor, 6. * scale)
                    .context("Capture toolbar is outside its monitor")?;
                let mut ui = UiCanvas::new(bounds.width as u32, bounds.height as u32)?;
                let offset = |r: Rect| ui_rect(r.x - bounds.x, r.y - bounds.y, r.width, r.height);
                let offset_divider = |d: CaptureDivider| CaptureDivider {
                    x: d.x - bounds.x,
                    y0: d.y0 - bounds.y,
                    y1: d.y1 - bounds.y,
                };
                let btn_radius = CAPTURE_CONTROL_RADIUS * scale;

                ui.capture_panel(offset(layout.bar), scale);
                for &divider in &layout.bar_dividers {
                    ui.capture_divider(offset_divider(divider), scale);
                }
                let more_tool_active = self
                    .editing
                    .tool
                    .is_some_and(|tool| self.toolbar.is_more_annotation(tool));
                for &(item, raw_cell) in &layout.bar_items {
                    let cell = offset(raw_cell);
                    let hovered = !suppress_hover && raw_cell.contains(self.cursor);
                    match item {
                        CaptureBarItem::More => {
                            let selected = self.editing.more_open || more_tool_active;
                            let pressed = self.editing.pressed_more && hovered;
                            let bg = if selected {
                                Some(if pressed {
                                    CAPTURE_SELECTED_PRESSED
                                } else if hovered {
                                    CAPTURE_SELECTED_HOVER
                                } else {
                                    CAPTURE_SELECTED_BG
                                })
                            } else if pressed {
                                Some(CAPTURE_PRESSED_BG)
                            } else if hovered {
                                Some(CAPTURE_MID_BG)
                            } else {
                                None
                            };
                            if let Some(color) = bg {
                                ui.rounded(cell, btn_radius, color, None);
                            }
                            ui.more_dots_icon(
                                cell,
                                scale,
                                if selected {
                                    CAPTURE_ACCENT
                                } else {
                                    CAPTURE_TEXT_PRIMARY
                                },
                            );
                        }
                        CaptureBarItem::Tool(ToolbarIcon::Longshot) => {
                            let pressed =
                                self.editing.pressed_tool == Some(ToolbarIcon::Longshot) && hovered;
                            let bg = if pressed {
                                CAPTURE_SELECTED_PRESSED
                            } else if hovered {
                                CAPTURE_SELECTED_BG
                            } else {
                                CAPTURE_SIDEBAR_BG
                            };
                            let border = if hovered || pressed {
                                CAPTURE_ACCENT
                            } else {
                                CAPTURE_BORDER
                            };
                            ui.rounded(cell, btn_radius, bg, None);
                            let inset = 0.5 * scale;
                            ui.rounded(
                                ui_rect(
                                    cell.x + inset,
                                    cell.y + inset,
                                    (cell.width - inset * 2.).max(0.),
                                    (cell.height - inset * 2.).max(0.),
                                ),
                                (btn_radius - inset).max(0.),
                                border,
                                Some(scale as f32),
                            );
                            let icon_scale = 0.68 * scale;
                            let icon_w = 24. * icon_scale;
                            let label_pix =
                                render_ui_text("长截图", 13. * scale, true, CAPTURE_TEXT_PRIMARY)?;
                            let key_pix = render_ui_text(
                                "L",
                                11. * scale,
                                true,
                                if hovered || pressed {
                                    CAPTURE_ACCENT
                                } else {
                                    CAPTURE_TEXT_SECONDARY
                                },
                            )?;
                            let gap_icon = 4. * scale;
                            let gap_key = 5. * scale;
                            let key_w = (f64::from(key_pix.width()) + 10. * scale).max(18. * scale);
                            let key_h = (f64::from(key_pix.height()) + 5. * scale).max(18. * scale);
                            let content_w =
                                icon_w + gap_icon + f64::from(label_pix.width()) + gap_key + key_w;
                            let start_x = cell.x + ((cell.width - content_w) / 2.).max(4. * scale);
                            ui.icon_scaled(
                                ToolbarIcon::Longshot,
                                start_x,
                                cell.y + (cell.height - icon_w) / 2.,
                                icon_scale,
                                CAPTURE_ACCENT,
                            );
                            let label_x = start_x + icon_w + gap_icon;
                            ui.pixmap(
                                &label_pix,
                                label_x,
                                cell.y + (cell.height - f64::from(label_pix.height())) / 2.,
                            );
                            let key_rect = ui_rect(
                                label_x + f64::from(label_pix.width()) + gap_key,
                                cell.y + (cell.height - key_h) / 2.,
                                key_w,
                                key_h,
                            );
                            ui.rounded(
                                key_rect,
                                4. * scale,
                                if hovered || pressed {
                                    CAPTURE_SELECTED_HOVER
                                } else {
                                    CAPTURE_MID_BG
                                },
                                None,
                            );
                            ui.rounded(
                                key_rect,
                                4. * scale,
                                CAPTURE_BORDER,
                                Some((0.9 * scale) as f32),
                            );
                            ui.centered(&key_pix, key_rect);
                        }
                        CaptureBarItem::Tool(ToolbarIcon::Copy) => {
                            let pressed =
                                self.editing.pressed_tool == Some(ToolbarIcon::Copy) && hovered;
                            let bg = if pressed {
                                CAPTURE_ACCENT_PRESSED
                            } else if hovered {
                                CAPTURE_ACCENT_HOVER
                            } else {
                                CAPTURE_ACCENT
                            };
                            ui.rounded(cell, btn_radius, bg, None);
                            let icon_scale = 0.78 * scale;
                            let icon_size = 24. * icon_scale;
                            ui.icon_scaled(
                                ToolbarIcon::Copy,
                                cell.x + (cell.width - icon_size) / 2.,
                                cell.y + (cell.height - icon_size) / 2.,
                                icon_scale,
                                CAPTURE_PANEL_BG,
                            );
                        }
                        CaptureBarItem::Tool(ToolbarIcon::Cancel) => {
                            let pressed =
                                self.editing.pressed_tool == Some(ToolbarIcon::Cancel) && hovered;
                            if pressed {
                                ui.rounded(cell, btn_radius, CAPTURE_DANGER_PRESSED, None);
                            } else if hovered {
                                ui.rounded(cell, btn_radius, CAPTURE_DANGER_HOVER, None);
                            }
                            let icon_scale = 0.78 * scale;
                            let icon_size = 24. * icon_scale;
                            ui.icon_scaled(
                                ToolbarIcon::Cancel,
                                cell.x + (cell.width - icon_size) / 2.,
                                cell.y + (cell.height - icon_size) / 2.,
                                icon_scale,
                                CAPTURE_DANGER,
                            );
                        }
                        CaptureBarItem::Tool(tool) => {
                            let selected = self.editing.tool == Some(tool)
                                || (tool == ToolbarIcon::Rectangle
                                    && self.editing.tool == Some(ToolbarIcon::Rounded));
                            let pressed = self.editing.pressed_tool == Some(tool) && hovered;
                            let bg = if selected {
                                Some(if pressed {
                                    CAPTURE_SELECTED_PRESSED
                                } else if hovered {
                                    CAPTURE_SELECTED_HOVER
                                } else {
                                    CAPTURE_SELECTED_BG
                                })
                            } else if pressed {
                                Some(CAPTURE_PRESSED_BG)
                            } else if hovered {
                                Some(CAPTURE_MID_BG)
                            } else {
                                None
                            };
                            if let Some(color) = bg {
                                ui.rounded(cell, btn_radius, color, None);
                            }
                            let icon_scale = 0.78 * scale;
                            let icon_size = 24. * icon_scale;
                            ui.icon_scaled(
                                tool,
                                cell.x + (cell.width - icon_size) / 2.,
                                cell.y + (cell.height - icon_size) / 2.,
                                icon_scale,
                                if selected {
                                    CAPTURE_ACCENT
                                } else {
                                    CAPTURE_TEXT_PRIMARY
                                },
                            );
                        }
                    }
                }

                if let Some(more_rect) = layout.more {
                    ui.capture_panel(offset(more_rect), scale);
                    for &divider in &layout.more_dividers {
                        ui.capture_divider(offset_divider(divider), scale);
                    }
                    for &(tool, raw_cell) in &layout.more_items {
                        let cell = offset(raw_cell);
                        let hovered = !suppress_hover && raw_cell.contains(self.cursor);
                        let selected = self.editing.tool == Some(tool)
                            || (tool == ToolbarIcon::Rectangle
                                && self.editing.tool == Some(ToolbarIcon::Rounded));
                        let pressed = self.editing.pressed_tool == Some(tool) && hovered;
                        let bg = if selected {
                            Some(if pressed {
                                CAPTURE_SELECTED_PRESSED
                            } else if hovered {
                                CAPTURE_SELECTED_HOVER
                            } else {
                                CAPTURE_SELECTED_BG
                            })
                        } else if pressed {
                            Some(CAPTURE_PRESSED_BG)
                        } else if hovered {
                            Some(CAPTURE_MID_BG)
                        } else {
                            None
                        };
                        if let Some(color) = bg {
                            ui.rounded(cell, btn_radius, color, None);
                        }
                        let fg = if selected {
                            CAPTURE_ACCENT
                        } else {
                            CAPTURE_TEXT_PRIMARY
                        };
                        let icon_scale = 0.68 * scale;
                        let icon_w = 24. * icon_scale;
                        let label_pix =
                            render_ui_text(more_tool_label(tool), 12.5 * scale, true, fg)?;
                        let gap = 4. * scale;
                        let content_w = icon_w + gap + f64::from(label_pix.width());
                        let start_x = cell.x + ((cell.width - content_w) / 2.).max(4. * scale);
                        ui.icon_scaled(
                            tool,
                            start_x,
                            cell.y + (cell.height - icon_w) / 2.,
                            icon_scale,
                            fg,
                        );
                        ui.pixmap(
                            &label_pix,
                            start_x + icon_w + gap,
                            cell.y + (cell.height - f64::from(label_pix.height())) / 2.,
                        );
                    }
                }

                if self.styles_visible() {
                    ui.capture_panel(offset(layout.properties), scale);
                    for &divider in &layout.style_dividers {
                        ui.capture_divider(offset_divider(divider), scale);
                    }
                    if layout.mosaic_controls {
                        for &(index, raw_cell) in &layout.style_items {
                            let cell = offset(raw_cell);
                            let hovered = !suppress_hover && raw_cell.contains(self.cursor);
                            let pressed = self.editing.pressed_style == Some(index) && hovered;
                            if index < MosaicMode::ALL.len() {
                                let mode = MosaicMode::ALL[index];
                                let active = self.editing.mosaic.mode == mode;
                                let bg = if active {
                                    Some(if pressed {
                                        CAPTURE_SELECTED_PRESSED
                                    } else if hovered {
                                        CAPTURE_SELECTED_HOVER
                                    } else {
                                        CAPTURE_SELECTED_BG
                                    })
                                } else if pressed {
                                    Some(CAPTURE_PRESSED_BG)
                                } else if hovered {
                                    Some(CAPTURE_MID_BG)
                                } else {
                                    None
                                };
                                if let Some(color) = bg {
                                    ui.rounded(cell, btn_radius, color, None);
                                }
                                ui.centered(
                                    &render_ui_text(
                                        mosaic_mode_short_label(mode),
                                        12. * scale,
                                        true,
                                        if active {
                                            CAPTURE_ACCENT
                                        } else {
                                            CAPTURE_TEXT_PRIMARY
                                        },
                                    )?,
                                    cell,
                                );
                            } else if index == 7 || index == 8 {
                                let delta = if index == 7 { -1 } else { 1 };
                                let enabled = self.editing.mosaic.can_step(delta);
                                if enabled {
                                    if pressed {
                                        ui.rounded(cell, btn_radius, CAPTURE_PRESSED_BG, None);
                                    } else if hovered {
                                        ui.rounded(cell, btn_radius, CAPTURE_MID_BG, None);
                                    }
                                }
                                let fg = if enabled {
                                    CAPTURE_TEXT_PRIMARY
                                } else {
                                    CAPTURE_TEXT_SECONDARY
                                };
                                let cx = cell.x + cell.width / 2.;
                                let cy = cell.y + cell.height / 2.;
                                let half = 4.5 * scale;
                                let stroke_w = (1.8 * scale) as f32;
                                ui.line(&[(cx - half, cy), (cx + half, cy)], fg, stroke_w);
                                if index == 8 {
                                    ui.line(&[(cx, cy - half), (cx, cy + half)], fg, stroke_w);
                                }
                            } else {
                                if pressed {
                                    ui.rounded(cell, btn_radius, CAPTURE_PRESSED_BG, None);
                                } else if hovered {
                                    ui.rounded(cell, btn_radius, CAPTURE_MID_BG, None);
                                }
                                let color = COLORS[index - 9];
                                let cx = cell.x + cell.width / 2.;
                                let cy = cell.y + cell.height / 2.;
                                ui.circle(cx, cy, 8.2 * scale, color, None);
                                ui.circle(
                                    cx,
                                    cy,
                                    8.2 * scale,
                                    CAPTURE_SWATCH_BORDER,
                                    Some((0.9 * scale) as f32),
                                );
                                if color == self.editing.style.argb {
                                    ui.circle(
                                        cx,
                                        cy,
                                        11. * scale,
                                        CAPTURE_ACCENT,
                                        Some((1.8 * scale) as f32),
                                    );
                                }
                            }
                        }
                        if let Some(raw_value_rect) = layout.mosaic_strength_rect {
                            let value_rect = offset(raw_value_rect);
                            ui.rounded(value_rect, 6. * scale, CAPTURE_SIDEBAR_BG, None);
                            ui.rounded(
                                value_rect,
                                6. * scale,
                                CAPTURE_BORDER,
                                Some((0.9 * scale) as f32),
                            );
                            let (label, fg) = if self.editing.mosaic.mode == MosaicMode::Solid {
                                ("—".to_string(), CAPTURE_TEXT_SECONDARY)
                            } else {
                                (
                                    format!("{}", self.editing.mosaic.strength().round() as u32),
                                    CAPTURE_TEXT_PRIMARY,
                                )
                            };
                            ui.centered(
                                &render_ui_text(&label, 12.5 * scale, true, fg)?,
                                value_rect,
                            );
                        }
                    } else {
                        for &(index, raw_cell) in &layout.style_items {
                            let cell = offset(raw_cell);
                            let hovered = !suppress_hover && raw_cell.contains(self.cursor);
                            let pressed = self.editing.pressed_style == Some(index) && hovered;
                            if index < 4 {
                                let tool = [
                                    ToolbarIcon::Rectangle,
                                    ToolbarIcon::Rounded,
                                    ToolbarIcon::Circle,
                                    ToolbarIcon::Fill,
                                ][index];
                                let active = if index == 3 {
                                    self.editing.style.fill
                                } else {
                                    self.editing.tool == Some(tool)
                                };
                                let bg = if active {
                                    Some(if pressed {
                                        CAPTURE_SELECTED_PRESSED
                                    } else if hovered {
                                        CAPTURE_SELECTED_HOVER
                                    } else {
                                        CAPTURE_SELECTED_BG
                                    })
                                } else if pressed {
                                    Some(CAPTURE_PRESSED_BG)
                                } else if hovered {
                                    Some(CAPTURE_MID_BG)
                                } else {
                                    None
                                };
                                if let Some(color) = bg {
                                    ui.rounded(cell, btn_radius, color, None);
                                }
                                let icon_scale = 0.68 * scale;
                                let icon_size = 24. * icon_scale;
                                ui.icon_scaled(
                                    tool,
                                    cell.x + (cell.width - icon_size) / 2.,
                                    cell.y + (cell.height - icon_size) / 2.,
                                    icon_scale,
                                    if active {
                                        CAPTURE_ACCENT
                                    } else {
                                        CAPTURE_TEXT_PRIMARY
                                    },
                                );
                            } else if index < 9 {
                                let width = WIDTHS[index - 4];
                                let active = width == self.editing.style.width;
                                let bg = if active {
                                    Some(if pressed {
                                        CAPTURE_SELECTED_PRESSED
                                    } else if hovered {
                                        CAPTURE_SELECTED_HOVER
                                    } else {
                                        CAPTURE_SELECTED_BG
                                    })
                                } else if pressed {
                                    Some(CAPTURE_PRESSED_BG)
                                } else if hovered {
                                    Some(CAPTURE_MID_BG)
                                } else {
                                    None
                                };
                                if let Some(color) = bg {
                                    ui.rounded(cell, btn_radius, color, None);
                                }
                                ui.centered(
                                    &render_ui_text(
                                        &format!("{}", width as u32),
                                        13. * scale,
                                        true,
                                        if active {
                                            CAPTURE_ACCENT
                                        } else {
                                            CAPTURE_TEXT_PRIMARY
                                        },
                                    )?,
                                    cell,
                                );
                            } else {
                                if pressed {
                                    ui.rounded(cell, btn_radius, CAPTURE_PRESSED_BG, None);
                                } else if hovered {
                                    ui.rounded(cell, btn_radius, CAPTURE_MID_BG, None);
                                }
                                let color = COLORS[index - 9];
                                let cx = cell.x + cell.width / 2.;
                                let cy = cell.y + cell.height / 2.;
                                ui.circle(cx, cy, 8.2 * scale, color, None);
                                ui.circle(
                                    cx,
                                    cy,
                                    8.2 * scale,
                                    CAPTURE_SWATCH_BORDER,
                                    Some((0.9 * scale) as f32),
                                );
                                if color == self.editing.style.argb {
                                    ui.circle(
                                        cx,
                                        cy,
                                        11. * scale,
                                        CAPTURE_ACCENT,
                                        Some((1.8 * scale) as f32),
                                    );
                                }
                            }
                        }
                    }
                }
                if let Some((text, rect)) = tooltip {
                    ui.capture_tooltip_box(&text, offset(rect), scale);
                }
                paint_sprite(
                    ui.image(),
                    (bounds.x - monitor.x) as i32,
                    (bounds.y - monitor.y) as i32,
                );
            }
            if let Some(notice) = self.privacy_notice()
                && self.toolbar_monitor().is_some_and(|m| m.bounds == monitor)
                && let Some((badge, x, y)) = render_privacy_notice(notice, monitor, scale)?
            {
                paint_sprite(badge, x, y);
            }
        }
        self.paint_longshot_hint(image, monitor, scale)?;
        Ok(())
    }
}

fn render_privacy_notice(
    notice: PrivacyNotice,
    monitor: Rect,
    scale: f64,
) -> Result<Option<(CapturedImage, i32, i32)>> {
    let (dot_color, border_color) = match notice {
        PrivacyNotice::Detecting => (CAPTURE_ACCENT, CAPTURE_ACCENT),
        PrivacyNotice::Empty | PrivacyNotice::TouchUp | PrivacyNotice::Miss => {
            (CAPTURE_TEXT_SECONDARY, CAPTURE_BORDER)
        }
        PrivacyNotice::Failed | PrivacyNotice::Preview => (CAPTURE_DANGER, CAPTURE_DANGER),
    };
    let text = render_ui_text(notice.label(), 13.5 * scale, true, CAPTURE_TEXT_PRIMARY)?;
    let dot_area = 12. * scale;
    let pad_x = 12. * scale;
    let width = pad_x * 2. + dot_area + f64::from(text.width());
    let height = (f64::from(text.height()) + 14. * scale).max(32. * scale);
    let x = ((monitor.width - width) / 2.).clamp(
        4. * scale,
        (monitor.width - width - 4. * scale).max(4. * scale),
    );
    let y = 16. * scale;
    let Some(bounds) = local_canvas_bounds(
        &[ui_rect(x, y, width, height)],
        ui_rect(0., 0., monitor.width, monitor.height),
        4. * scale,
    ) else {
        return Ok(None);
    };
    let mut badge = UiCanvas::new(bounds.width as u32, bounds.height as u32)?;
    let capsule = ui_rect(x - bounds.x, y - bounds.y, width, height);
    badge.capture_badge(capsule, scale, border_color, 1.25);
    badge.circle(
        capsule.x + pad_x + 3. * scale,
        capsule.y + capsule.height / 2.,
        3. * scale,
        dot_color,
        None,
    );
    badge.pixmap(
        &text,
        capsule.x + pad_x + dot_area,
        capsule.y + (capsule.height - f64::from(text.height())) / 2.,
    );
    Ok(Some((badge.image(), bounds.x as i32, bounds.y as i32)))
}
fn prepare_frame<'a>(
    scratch: &'a mut Option<CapturedImage>,
    background: &CapturedImage,
) -> &'a mut CapturedImage {
    if let Some(frame) = scratch {
        frame.width = background.width;
        frame.height = background.height;
        frame.pixels.clone_from(&background.pixels);
        frame
    } else {
        scratch.insert(background.clone())
    }
}

impl OverlaySurface {
    fn paint(&self) -> Result<()> {
        let state = self.state.borrow();
        let (monitor, source) = &state.monitors[self.monitor];
        let mut masked = self.masked.borrow_mut();
        if masked
            .as_ref()
            .is_none_or(|(color, _)| *color != state.mask)
        {
            let mut image = source.as_ref().clone();
            let alpha = (state.mask >> 24) as u16;
            for pixel in image.pixels.as_chunks_mut::<4>().0 {
                for (channel, shift) in pixel[..3].iter_mut().zip([0, 8, 16]) {
                    *channel = ((*channel as u16 * (255 - alpha)
                        + ((state.mask >> shift) & 255) as u16 * alpha)
                        / 255) as u8;
                }
            }
            *masked = Some((state.mask, image));
        }
        let mut scratch = self.scratch.borrow_mut();
        let mut cached = self.backdrop.borrow_mut();
        if let Some(preview) = state.mark_preview(monitor)? {
            let target = self.target.borrow();
            if cached
                .as_ref()
                .is_none_or(|cache| cache.epoch != state.preview_epoch)
            {
                let image = prepare_frame(&mut scratch, &masked.as_ref().unwrap().1);
                let (underlay, overlays) = preview.prepare(source, image)?;
                let mut controls = Vec::with_capacity(2);
                state.paint_controls_cached(image, monitor.bounds, Some(&mut controls))?;
                *cached = Some(MarkBackdrop {
                    controls,
                    epoch: state.preview_epoch,
                    texture: target.freeze(image)?,
                    underlay,
                    overlays,
                });
            }
            let cache = cached.as_mut().unwrap();
            let frame = scratch.as_mut().unwrap();
            let regions = preview.regions();
            if !regions.is_empty() {
                preview.paint(&cache.underlay, &cache.overlays, frame, &regions)?;
                state.paint_controls_cached(frame, monitor.bounds, Some(&mut cache.controls))?;
            }
            return target.present_mark(&cache.texture, frame, &preview, &regions);
        }
        *cached = None;
        let image = prepare_frame(&mut scratch, &masked.as_ref().unwrap().1);
        drop(masked);
        let has_marks = state.editing.phase == CapturePhase::Editing
            && (!state.editing.scene.marks().is_empty() || !state.editing.points.is_empty());
        let local_clip = has_marks
            .then(|| state.local_rect_selection(monitor))
            .flatten();
        if local_clip.is_none()
            && let Some(rect) = state.selection
            && let Some(overlap) = rect.intersection(monitor.bounds)
        {
            let x0 = (overlap.x - monitor.bounds.x).max(0.) as usize;
            let y0 = (overlap.y - monitor.bounds.y).max(0.) as usize;
            let x1 = ((overlap.x + overlap.width - monitor.bounds.x).ceil() as usize)
                .min(image.width as usize);
            let y1 = ((overlap.y + overlap.height - monitor.bounds.y).ceil() as usize)
                .min(image.height as usize);
            let shaped = matches!(
                state.shape,
                SelectionShape::Rounded { .. } | SelectionShape::Polygon(_)
            );
            for y in y0..y1 {
                if !shaped {
                    let start = (y * image.width as usize + x0) * 4;
                    let end = (y * image.width as usize + x1) * 4;
                    image.pixels[start..end].copy_from_slice(&source.pixels[start..end]);
                } else {
                    for x in x0..x1 {
                        if state.shape.includes(
                            Point {
                                x: monitor.bounds.x + x as f64,
                                y: monitor.bounds.y + y as f64,
                            },
                            rect,
                        ) {
                            let i = (y * image.width as usize + x) * 4;
                            image.pixels[i..i + 4].copy_from_slice(&source.pixels[i..i + 4]);
                        }
                    }
                }
            }
        }
        if has_marks {
            let scene = &state.editing.scene;
            if let Some(clip) = local_clip {
                let pending = state
                    .pending_mark()
                    .map(|(kind, style)| scene.pending_mark(kind, style));
                let selected = pending.as_ref().map(|mark| mark.id).or(scene.selected());
                let mut rendered = Scene::render_opaque_scene(
                    &scene.display_marks(),
                    source.crop(clip)?,
                    state.editing.text.as_ref(),
                    pending.as_ref(),
                    selected,
                )?;
                state.paint_mask_close(&mut rendered);
                blit_opaque(image, &rendered, clip.x as usize, clip.y as usize);
            } else {
                let (selected, rect) = state.selection_image(true)?;
                composite_image(
                    image,
                    &selected,
                    (rect.x - monitor.bounds.x) as i32,
                    (rect.y - monitor.bounds.y) as i32,
                );
            }
        }
        if !state.passive
            && state.editing.phase == CapturePhase::Selecting
            && monitor.bounds.contains(state.cursor)
        {
            let cx = (state.cursor.x - monitor.bounds.x) as i32;
            let cy = (state.cursor.y - monitor.bounds.y) as i32;
            let scale = (f64::from(monitor.dpi) / 96.).max(1.25);
            let zoom = (10. * scale).round() as i32;
            let extent = 11 * zoom;
            let gap = (24. * scale).round() as i32;
            let left = (cx + gap).min(image.width as i32 - extent - 4).max(0);
            let top = (cy + gap).min(image.height as i32 - extent - 4).max(0);
            for y in 0..extent {
                for x in 0..extent {
                    let sx = (cx + x / zoom - 5).clamp(0, source.width as i32 - 1);
                    let sy = (cy + y / zoom - 5).clamp(0, source.height as i32 - 1);
                    let dx = left + x;
                    let dy = top + y;
                    if dx >= image.width as i32 || dy >= image.height as i32 {
                        continue;
                    }
                    let src = (sy as usize * source.width as usize + sx as usize) * 4;
                    let dst = (dy as usize * image.width as usize + dx as usize) * 4;
                    image.pixels[dst..dst + 4].copy_from_slice(&source.pixels[src..src + 4]);
                    if x % zoom == 0 || y % zoom == 0 {
                        image.pixels[dst..dst + 3].fill(80);
                    }
                    if ((5 * zoom..6 * zoom).contains(&x) && (y == 5 * zoom || y == 6 * zoom - 1))
                        || ((5 * zoom..6 * zoom).contains(&y)
                            && (x == 5 * zoom || x == 6 * zoom - 1))
                    {
                        image.pixels[dst..dst + 3].copy_from_slice(&[0, 0, 255]);
                    }
                }
            }
            let rgb = sample_color(source, monitor.bounds, state.cursor)
                .context("Capture pointer is outside the monitor image")?;
            let color = format_color(rgb, COLOR_FORMATS[state.color_format]);
            let label = format!("{}  ({})", color, format_coordinate(state.cursor));
            draw_pixel_label(image, &label, left, top + extent + 2, scale)?;
        }
        state.paint_controls(image, monitor.bounds)?;
        self.target.borrow_mut().draw(image)
    }
}

fn hide_capture_windows(windows: &[isize], wake: Option<isize>) {
    // ShowWindow synchronously re-enters overlay_proc. Call only after releasing OverlayState.
    for &window in windows {
        unsafe {
            let _ = ShowWindow(HWND(window as *mut _), SW_HIDE);
        }
    }
    if let Some(wake) = wake {
        orbment_ui::wake(HWND(wake as *mut _));
    }
}

fn keyboard_selection(
    rect: Rect,
    key: u16,
    resize: bool,
    shift: bool,
    desktop: Rect,
) -> Option<Rect> {
    let step = if shift { 10. } else { 1. };
    let (dx, dy) = match key {
        0x25 => (-step, 0.),
        0x26 => (0., -step),
        0x27 => (step, 0.),
        0x28 => (0., step),
        _ => return None,
    };
    let mut rect = rect.intersection(desktop)?;
    if resize {
        rect.width = (rect.width + dx).clamp(1., desktop.x + desktop.width - rect.x);
        rect.height = (rect.height + dy).clamp(1., desktop.y + desktop.height - rect.y);
    } else {
        rect.x = (rect.x + dx).clamp(desktop.x, desktop.x + desktop.width - rect.width);
        rect.y = (rect.y + dy).clamp(desktop.y, desktop.y + desktop.height - rect.height);
    }
    Some(rect)
}

fn sample_color(image: &CapturedImage, bounds: Rect, point: Point) -> Option<[u8; 3]> {
    if !bounds.contains(point) {
        return None;
    }
    let x = (point.x - bounds.x).floor() as u32;
    let y = (point.y - bounds.y).floor() as u32;
    if x >= image.width || y >= image.height {
        return None;
    }
    let offset = (y as usize * image.width as usize + x as usize) * 4;
    let pixel = image.pixels.get(offset..offset + 4)?;
    Some([pixel[2], pixel[1], pixel[0]])
}

fn format_coordinate(point: Point) -> String {
    format!("{}, {}", point.x as i32, point.y as i32)
}

fn handle_cursor(handle: usize) -> PCWSTR {
    match handle {
        0 | 4 => IDC_SIZENWSE,
        2 | 6 => IDC_SIZENESW,
        1 | 5 => IDC_SIZENS,
        _ => IDC_SIZEWE,
    }
}

fn resized_selection_with_handle(
    rect: Rect,
    handle: usize,
    point: Point,
    desktop: Rect,
) -> (Rect, usize) {
    resize_rect_by_handle(rect, handle, point, 1., Some(desktop))
}

#[cfg(test)]
fn resized_selection(rect: Rect, handle: usize, point: Point, desktop: Rect) -> Rect {
    resized_selection_with_handle(rect, handle, point, desktop).0
}

fn screen_pointer(hwnd: HWND, lparam: LPARAM) -> Result<Point> {
    let mut point = POINT {
        x: lparam.0 as u16 as i16 as i32,
        y: (lparam.0 >> 16) as u16 as i16 as i32,
    };
    ensure!(
        unsafe { ClientToScreen(hwnd, &mut point) }.as_bool(),
        "Cannot locate capture pointer"
    );
    Ok(Point {
        x: f64::from(point.x),
        y: f64::from(point.y),
    })
}

unsafe extern "system" fn overlay_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const OverlaySurface;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        let surface = &*ptr;
        let shared = surface.state.clone();
        let monitor_index = surface.monitor;
        let Ok(state) = shared.try_borrow() else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };
        let passive = state.passive;
        let finished = state.finished;
        drop(state);
        if finished || (passive && !matches!(message, WM_PAINT | WM_ERASEBKGND)) {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        if message == WM_ERASEBKGND {
            return LRESULT(1);
        }
        if message == WM_PAINT {
            let mut paint = PAINTSTRUCT::default();
            BeginPaint(hwnd, &mut paint);
            let result = surface.paint();
            let _ = EndPaint(hwnd, &paint);
            if let Err(error) = result {
                let mut state = shared.borrow_mut();
                state.events.push(CaptureEvent::Error(error.to_string()));
                let wake = state.wake;
                drop(state);
                hide_capture_windows(&[], wake);
            }
            return LRESULT(0);
        }
        let Ok(mut state) = shared.try_borrow_mut() else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };
        let mut complete = None;
        let mut copy_text = None;
        let mut cancel = false;
        let mut release_capture = false;
        let result = (|| -> Result<bool> {
            if let Some(editor) = &mut state.editing.text {
                let id = editor.mark_id;
                match editor.handle_message(hwnd, message, wparam, lparam) {
                    EditResult::Changed => {
                        state.invalidate_windows();
                        return Ok(true);
                    }
                    EditResult::Commit(comment) => {
                        state.editing.scene.apply_comment(id, comment);
                        state.editing.scene.commit_edit();
                        state.editing.text = None;
                        state.redraw();
                        return Ok(true);
                    }
                    EditResult::Cancel => {
                        state.editing.scene.cancel_edit();
                        state.editing.text = None;
                        state.redraw();
                        return Ok(true);
                    }
                    EditResult::Unhandled => {}
                }
            }
            match message {
                WM_TIMER if wparam.0 == 1 => {
                    if state.editing.phase == CapturePhase::Selecting {
                        let mut changed = state.expire_pending_click(Instant::now());
                        if state.origin.is_none()
                            && state.editing.pending_click.is_none()
                            && state.editing.probe_point != Some(state.cursor)
                        {
                            changed |= state.smart_hover(hwnd);
                        }
                        if changed {
                            state.redraw();
                        }
                    }
                }
                WM_TIMER if wparam.0 == PRIVACY_NOTICE_TIMER_ID => {
                    state.handle_privacy_notice_timer(hwnd);
                }
                WM_SETCURSOR => {
                    let cursor = state.cursor_for(state.cursor);
                    SetCursor(Some(LoadCursorW(None, cursor)?));
                }
                WM_MOUSEMOVE => {
                    let mut cursor = POINT::default();
                    GetCursorPos(&mut cursor)?;
                    let point = Point {
                        x: cursor.x as f64,
                        y: cursor.y as f64,
                    };
                    if point == state.cursor {
                        return Ok(true);
                    }
                    let previous = state.cursor;
                    state.cursor = point;
                    if state.editing.phase == CapturePhase::Selecting {
                        if let Some(origin) = state.origin {
                            if state.editing.selecting_dragged
                                || (point.x - origin.x).hypot(point.y - origin.y) > 3.
                            {
                                state.begin_manual_drag(origin, point);
                            }
                        } else if let Some(pending) = state.editing.pending_click
                            && (point.x - pending.point.x).hypot(point.y - pending.point.y) > 3.
                        {
                            state.editing.pending_click = None;
                        }
                    } else if state.editing.mark_drag.is_some() {
                        state.drag_mark(point);
                        SetCursor(Some(LoadCursorW(None, state.cursor_for(point))?));
                    } else if state.editing.drag.is_some() {
                        state.drag_selection(point, virtual_desktop());
                        SetCursor(Some(LoadCursorW(None, state.cursor_for(point))?));
                    } else if !state.editing.points.is_empty() {
                        state.annotation_point(point);
                    } else {
                        // The cursor is native. Repaint only for a toolbar hover transition.
                        if state.toolbar_layout().is_none_or(|layout| {
                            layout.hovered_item(previous) == layout.hovered_item(point)
                                && layout.style_at(previous) == layout.style_at(point)
                        }) {
                            return Ok(true);
                        }
                        if state.editing.text.is_some() {
                            state.redraw();
                            return Ok(true);
                        }
                    }
                    state.invalidate_windows();
                }
                PROBE_MESSAGE => {
                    let mut changed = false;
                    let desktop = virtual_desktop();
                    while let Ok(result) = state.probe.results.try_recv() {
                        let (updated, action) = state.handle_probe_result(result, desktop);
                        changed |= updated;
                        if let Some(action) = action {
                            complete = Some(action);
                            break;
                        }
                    }
                    if changed {
                        state.redraw();
                    }
                }
                PRIVACY_READY_MESSAGE => {
                    state.handle_privacy_ready();
                }
                WM_LBUTTONDOWN => {
                    state.cursor = screen_pointer(hwnd, lparam)?;
                    let point = state.cursor;
                    let _ = SetForegroundWindow(hwnd);
                    let _ = SetFocus(Some(hwnd));
                    if state.editing.phase == CapturePhase::Selecting {
                        state.begin_selection_press(hwnd, point);
                        SetCapture(hwnd);
                    } else {
                        state.commit_text();
                        if state.press_control(point) {
                            SetCapture(hwnd);
                        } else if state.mask_close_hit(point) {
                            state.editing.scene.delete_selected();
                        } else if state.begin_mark_drag(point) {
                            SetCapture(hwnd);
                        } else if let Some(rect) = state.selection {
                            if let Some(handle) = state.handle_at(point) {
                                state.editing.drag = Some(SelectionDrag::Resize {
                                    handle,
                                    active_handle: handle,
                                    rect,
                                });
                                SetCapture(hwnd);
                            } else if rect.contains(point) {
                                let local = state.local_point(point);
                                match state.editing.tool {
                                    Some(ToolbarIcon::Serial) => {
                                        let style = state.editing.style.clone();
                                        state.editing.scene.add_sequence(
                                            local,
                                            style.font.size.max(12.),
                                            style,
                                        );
                                    }
                                    Some(ToolbarIcon::Text) => {
                                        let style = state.editing.style.clone();
                                        state.editing.scene.begin_edit();
                                        let id = state.editing.scene.add(
                                            MarkKind::Text {
                                                position: local,
                                                text: String::new(),
                                                angle: 0.,
                                            },
                                            style.clone(),
                                        );
                                        let editor = ArrowCommentEditor::new(
                                            id,
                                            ArrowComment {
                                                font: style.font,
                                                ..Default::default()
                                            },
                                        );
                                        let monitor = state.monitors[monitor_index].0.bounds;
                                        editor.reposition(
                                            hwnd,
                                            &[point],
                                            Point {
                                                x: monitor.x,
                                                y: monitor.y,
                                            },
                                            1.,
                                        );
                                        state.editing.text = Some(editor);
                                    }
                                    Some(_) => {
                                        state.editing.points = vec![local];
                                        SetCapture(hwnd);
                                    }
                                    None => {
                                        state.editing.drag =
                                            Some(SelectionDrag::Move { start: point, rect });
                                        SetCapture(hwnd);
                                    }
                                }
                            }
                        }
                    }
                    state.redraw();
                }
                WM_LBUTTONUP => {
                    release_capture = true;
                    state.cursor = screen_pointer(hwnd, lparam)?;
                    let point = state.cursor;
                    let (control_press, tool) = state.release_control(point);
                    if let Some(tool) = tool {
                        cancel = tool == ToolbarIcon::Cancel;
                        complete = tool.action();
                    }
                    if control_press {
                        state.redraw();
                        return Ok(true);
                    }
                    if state.editing.phase == CapturePhase::Selecting {
                        complete = state.release_selection(virtual_desktop());
                    } else {
                        state.finish_pointer_edit(point);
                    }
                    state.redraw();
                }
                WM_CANCELMODE | WM_CAPTURECHANGED => {
                    state.cancel_pointer();
                    release_capture = message == WM_CANCELMODE;
                    state.redraw();
                }
                WM_LBUTTONDBLCLK => {
                    state.cursor = screen_pointer(hwnd, lparam)?;
                    let point = state.cursor;
                    if state.press_control(point) {
                        SetCapture(hwnd);
                        state.redraw();
                    } else if state.editing.phase == CapturePhase::Editing
                        && state.selection.is_some_and(|r| r.contains(state.cursor))
                    {
                        if state.edit_text_at(point) {
                            if let Some(editor) = &state.editing.text {
                                let monitor = state.monitors[monitor_index].0.bounds;
                                editor.reposition(
                                    hwnd,
                                    &[point],
                                    Point {
                                        x: monitor.x,
                                        y: monitor.y,
                                    },
                                    1.,
                                );
                            }
                            state.redraw();
                        } else {
                            complete = Some(CaptureAction::Copy);
                        }
                    }
                }
                WM_MOUSEWHEEL if state.editing.phase == CapturePhase::Selecting => {
                    let backwards = ((wparam.0 >> 16) as u16 as i16) < 0;
                    if state.step_hierarchy(backwards) {
                        state.redraw();
                    }
                }
                WM_KEYDOWN => {
                    let flags = KeyFlags {
                        control: GetKeyState(VK_CONTROL.0 as i32) < 0,
                        shift: GetKeyState(VK_SHIFT.0 as i32) < 0,
                        alt: GetKeyState(VK_MENU.0 as i32) < 0,
                        repeat: is_key_repeat(lparam),
                    };
                    match state.handle_key_down(
                        wparam.0 as u16,
                        flags,
                        virtual_desktop(),
                        &SELECTION_HISTORY,
                    ) {
                        Some(CaptureKey::Cancel) => cancel = true,
                        Some(CaptureKey::Image(action)) => complete = Some(action),
                        Some(CaptureKey::Text(kind)) => {
                            let mut point = POINT::default();
                            GetCursorPos(&mut point)?;
                            state.cursor = Point {
                                x: point.x as f64,
                                y: point.y as f64,
                            };
                            copy_text = Some(kind);
                        }
                        Some(CaptureKey::Handled) => state.redraw(),
                        None => return Ok(false),
                    }
                }
                WM_RBUTTONUP => {
                    if state.editing.drag.is_some() || state.editing.mark_drag.is_some() {
                        state.cancel_pointer();
                        release_capture = true;
                        state.redraw();
                    } else if state.editing.phase == CapturePhase::Selecting
                        || !state.selection.is_some_and(|r| r.contains(state.cursor))
                    {
                        cancel = true;
                    } else {
                        state.commit_text();
                        state.cancel_pointer();
                        release_capture = true;
                        state.editing.scene.clear_selection();
                        state.exit_touchup();
                        state.editing.tool = None;
                        state.editing.more_open = false;
                        state.redraw();
                    }
                }
                WM_CLOSE => cancel = true,
                WM_DPICHANGED => {}
                _ => return Ok(false),
            }
            Ok(true)
        })();
        let mut windows = Vec::new();
        if cancel {
            release_capture = true;
            windows = state.cancel();
        } else if let Some(kind) = copy_text {
            release_capture = true;
            match state.finish_text(kind) {
                Ok(handles) => windows = handles,
                Err(error) => state.events.push(CaptureEvent::Error(error.to_string())),
            }
        } else if let Some(action) = complete {
            release_capture = true;
            // Save is dispatched by the owner after it destroys the completed overlay.
            match state.finish(action) {
                Ok(handles) => windows = handles,
                Err(error) => state.events.push(CaptureEvent::Error(error.to_string())),
            }
        }
        let handled = match result {
            Ok(handled) => handled,
            Err(error) => {
                state.events.push(CaptureEvent::Error(error.to_string()));
                true
            }
        };
        let wake = if state.events.is_empty() {
            None
        } else {
            state.wake
        };
        drop(state);
        if release_capture && GetCapture() == hwnd {
            let _ = ReleaseCapture();
        }
        hide_capture_windows(&windows, wake);
        if handled {
            LRESULT(0)
        } else {
            DefWindowProcW(
                hwnd,
                message,
                wparam,
                if message == WM_IME_SETCONTEXT {
                    orbment_ui::ime::Imm32::context_flags(lparam)
                } else {
                    lparam
                },
            )
        }
    }
}

/// RGB channel template tokens encode the component and format (`%ReX`, `%GrD`).
pub fn format_color(rgb: [u8; 3], template: &str) -> String {
    orbment_core::utilities::Rgb {
        r: rgb[0],
        g: rgb[1],
        b: rgb[2],
    }
    .format_template(template)
}

fn draw_pixel_label(
    image: &mut CapturedImage,
    label: &str,
    left: i32,
    top: i32,
    scale: f64,
) -> Result<()> {
    let text = render_ui_text(label, 13.5 * scale, true, CAPTURE_TEXT_PRIMARY)?;
    let pad = (3. * scale).ceil();
    let card_w = f64::from(text.width()) + 20. * scale;
    let card_h = (f64::from(text.height()) + 12. * scale).max(30. * scale);
    let width = (card_w + pad * 2.).ceil() as u32;
    let height = (card_h + pad * 2. + 2. * scale).ceil() as u32;
    let left = (left - pad as i32).clamp(0, image.width.saturating_sub(width) as i32);
    let top = (top - pad as i32).clamp(0, image.height.saturating_sub(height) as i32);
    let mut ui = UiCanvas::new(width, height)?;
    let rect = ui_rect(pad, pad, card_w, card_h);
    ui.capture_badge(rect, scale, CAPTURE_BORDER, 1.0);
    ui.centered(&text, rect);
    composite_image(image, &ui.image(), left, top);
    Ok(())
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum RecordingControl {
    SystemAudio,
    Microphone,
    Format,
    Begin,
    Pause,
    Stop,
    Cancel,
}

struct RecordingToolbarLayout {
    scale: f64,
    card: Rect,
    status: Rect,
    buttons: Vec<(Rect, RecordingControl)>,
    separators: Vec<f64>,
}

fn recording_tooltip_bounds(
    text: &tiny_skia::Pixmap,
    button: Rect,
    card: Rect,
    scale: f64,
    work: Rect,
) -> Rect {
    let mut bounds = tooltip_bounds(
        text,
        Point {
            x: button.x + button.width / 2.,
            y: card.y,
        },
        scale,
        work,
    );
    if card.y - bounds.height - 6. * scale < work.y + 4. * scale {
        bounds.y = card.y + card.height + 6. * scale;
    }
    bounds
}

struct RecordingHudState {
    region: Rect,
    work: Rect,
    scale: f64,
    frame: HWND,
    toolbar: HWND,
    system_audio: bool,
    microphone: bool,
    encode_format: u32,
    active: bool,
    pending: bool,
    closed: bool,
    started: Option<Instant>,
    pause_started: Option<Instant>,
    paused_elapsed: Duration,
    position: Option<Point>,
    drag: Option<(POINT, Point)>,
    pressed: Option<RecordingControl>,
    hovered: Option<RecordingControl>,
    card: Rect,
    buttons: Vec<(Rect, RecordingControl)>,
    events: Vec<crate::VisionEvent>,
    wake: Option<isize>,
}

pub(crate) struct RecordingHud {
    state: Box<RefCell<RecordingHudState>>,
}

impl RecordingHud {
    pub(crate) fn new(
        region: Rect,
        system_audio: bool,
        microphone: bool,
        encode_format: u32,
        wake: Option<isize>,
    ) -> Result<Self> {
        let region = region.validate()?;
        ensure!(
            region.width >= 2. && region.height >= 2.,
            "Recording region is too small"
        );
        ensure!(
            encode_format <= 2,
            "Recording format must be MP4, GIF or WebP"
        );
        let displays = monitors()?;
        let monitor = displays
            .iter()
            .max_by(|a, b| {
                let overlap = |m: &Monitor| {
                    region
                        .intersection(m.bounds)
                        .map_or(0., |r| r.width * r.height)
                };
                overlap(a).total_cmp(&overlap(b))
            })
            .context("No recording monitor")?;
        ensure!(
            region.intersection(monitor.bounds).is_some(),
            "Recording region is off-screen"
        );
        let mut info = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            ensure!(
                GetMonitorInfoW(HMONITOR(monitor.handle as *mut _), &mut info).as_bool(),
                "Cannot read recording monitor"
            );
        }
        let hud = Self {
            state: Box::new(RefCell::new(RecordingHudState {
                region,
                work: rectangle(info.rcWork),
                scale: (f64::from(monitor.dpi) / 96.).max(1.25),
                frame: HWND::default(),
                toolbar: HWND::default(),
                system_audio,
                microphone,
                encode_format,
                active: false,
                pending: false,
                closed: false,
                started: None,
                pause_started: None,
                paused_elapsed: Duration::ZERO,
                position: None,
                drag: None,
                pressed: None,
                hovered: None,
                card: Rect::default(),
                buttons: Vec::new(),
                events: Vec::new(),
                wake,
            })),
        };
        unsafe {
            let previous = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let creation = (|| -> Result<()> {
                let instance = GetModuleHandleW(None)?;
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(recording_hud_proc),
                    hInstance: instance.into(),
                    hCursor: LoadCursorW(None, IDC_ARROW)?,
                    lpszClassName: w!("OrbmentRecordingHud"),
                    ..Default::default()
                });
                for is_frame in [true, false] {
                    let hwnd = CreateWindowExW(
                        WS_EX_LAYERED
                            | WS_EX_TOPMOST
                            | WS_EX_TOOLWINDOW
                            | if is_frame {
                                WS_EX_TRANSPARENT | WS_EX_NOACTIVATE
                            } else {
                                WINDOW_EX_STYLE(0)
                            },
                        w!("OrbmentRecordingHud"),
                        if is_frame {
                            w!("Orbment Recording Region")
                        } else {
                            w!("Orbment Recording Controls")
                        },
                        WS_POPUP,
                        region.x as i32,
                        region.y as i32,
                        1,
                        1,
                        None,
                        None,
                        Some(instance.into()),
                        None,
                    )?;
                    {
                        let mut state = hud.state.borrow_mut();
                        if is_frame {
                            state.frame = hwnd;
                        } else {
                            state.toolbar = hwnd;
                        }
                    }
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, &*hud.state as *const _ as isize);
                    SetWindowDisplayAffinity(hwnd, WDA_EXCLUDEFROMCAPTURE)?;
                }
                {
                    let mut state = hud.state.borrow_mut();
                    state.draw_frame()?;
                    state.draw_toolbar()?;
                    ensure!(
                        SetTimer(Some(state.toolbar), 1, 250, None) != 0,
                        "Cannot start recording HUD timer"
                    );
                }
                for hwnd in hud.handles() {
                    let _ = ShowWindow(HWND(hwnd as *mut _), SW_SHOWNOACTIVATE);
                }
                Ok(())
            })();
            SetThreadDpiAwarenessContext(previous);
            creation?;
        }
        Ok(hud)
    }
    pub(crate) fn handles(&self) -> [isize; 2] {
        let state = self.state.borrow();
        [state.frame.0 as isize, state.toolbar.0 as isize]
    }
    pub(crate) fn set_wake_hwnd(&mut self, hwnd: isize) {
        self.state.borrow_mut().wake = Some(hwnd);
    }
    pub(crate) fn set_active(&mut self, active: bool) {
        let mut state = self.state.borrow_mut();
        let changed = state.active != active;
        if changed {
            state.started = active.then(Instant::now);
            state.pause_started = None;
            state.paused_elapsed = Duration::ZERO;
            state.cancel_pointer();
            state.hovered = None;
        }
        state.active = active;
        state.pending = false;
        if let Err(error) = state.draw_frame().and_then(|_| state.draw_toolbar()) {
            state.emit(crate::VisionEvent::Error(format!(
                "Recording controls: {error:#}"
            )));
        }
        let toolbar = state.toolbar;
        drop(state);
        if changed {
            unsafe {
                if GetCapture() == toolbar {
                    let _ = ReleaseCapture();
                }
            }
        }
    }
    pub(crate) fn poll(&mut self) -> Vec<crate::VisionEvent> {
        std::mem::take(&mut self.state.borrow_mut().events)
    }
    pub(crate) fn closed(&self) -> bool {
        self.state.borrow().closed
    }
}

impl Drop for RecordingHud {
    fn drop(&mut self) {
        for handle in self.handles() {
            let hwnd = HWND(handle as *mut _);
            if !hwnd.is_invalid() {
                unsafe {
                    let _ = KillTimer(Some(hwnd), 1);
                    SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                    let _ = DestroyWindow(hwnd);
                }
            }
        }
    }
}

impl RecordingHudState {
    fn emit(&mut self, event: crate::VisionEvent) {
        self.events.push(event);
        if let Some(wake) = self.wake {
            orbment_ui::wake(HWND(wake as *mut _));
        }
    }
    fn elapsed(&self) -> Duration {
        self.started.map_or(Duration::ZERO, |start| {
            self.pause_started
                .unwrap_or_else(Instant::now)
                .saturating_duration_since(start)
                .saturating_sub(self.paused_elapsed)
        })
    }
    fn draw_frame(&self) -> Result<()> {
        let width = self.region.width.ceil() as u32 + 8;
        let height = self.region.height.ceil() as u32 + 8;
        let color = if self.active { 0xfff5222d } else { 0xff1677ff };
        let mut ui = UiCanvas::new(width, height)?;
        let desktop = virtual_desktop();
        let origin = Point {
            x: self.region.x.floor() - 4.,
            y: self.region.y.floor() - 4.,
        };
        // Keep the border visible even when a selection touches the desktop edge.
        let left = 2f64.max(desktop.x - origin.x + 2.);
        let top = 2f64.max(desktop.y - origin.y + 2.);
        let right = (f64::from(width) - 2.).min(desktop.x + desktop.width - origin.x - 2.);
        let bottom = (f64::from(height) - 2.).min(desktop.y + desktop.height - origin.y - 2.);
        ui.rounded(
            ui_rect(left, top, right - left, bottom - top),
            0.,
            color,
            Some(3.),
        );
        let length = (22. * self.scale).min((right - left).min(bottom - top).max(0.) / 2.);
        for (x, y, dx, dy) in [
            (left, top, 1., 1.),
            (right, top, -1., 1.),
            (left, bottom, 1., -1.),
            (right, bottom, -1., -1.),
        ] {
            ui.line(
                &[(x, y + length * dy), (x, y), (x + length * dx, y)],
                color,
                4.,
            );
        }
        unsafe {
            SetWindowPos(
                self.frame,
                Some(HWND_TOPMOST),
                self.region.x.floor() as i32 - 4,
                self.region.y.floor() as i32 - 4,
                width as i32,
                height as i32,
                SWP_NOACTIVATE,
            )?;
        }
        ui.present_layered(self.frame)
    }
    fn draw_toolbar(&mut self) -> Result<()> {
        let mut monitor = MONITORINFO {
            cbSize: size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        unsafe {
            let dpi = GetDpiForWindow(self.toolbar);
            if dpi != 0 {
                self.scale = (f64::from(dpi) / 96.).max(1.25);
            }
            if GetMonitorInfoW(
                MonitorFromWindow(self.toolbar, MONITOR_DEFAULTTONEAREST),
                &mut monitor,
            )
            .as_bool()
            {
                self.work = rectangle(monitor.rcWork);
            }
        }
        let (ui, bounds) = self.toolbar_canvas()?;
        unsafe {
            SetWindowPos(
                self.toolbar,
                Some(HWND_TOPMOST),
                bounds.x as i32,
                bounds.y as i32,
                bounds.width as i32,
                bounds.height as i32,
                SWP_NOACTIVATE,
            )?;
        }
        ui.present_layered(self.toolbar)
    }
    fn toolbar_layout(&self, status_width: f64) -> RecordingToolbarLayout {
        let controls: &[RecordingControl] = if self.active {
            &[
                RecordingControl::Pause,
                RecordingControl::Stop,
                RecordingControl::Cancel,
            ]
        } else {
            &[
                RecordingControl::SystemAudio,
                RecordingControl::Microphone,
                RecordingControl::Format,
                RecordingControl::Begin,
                RecordingControl::Cancel,
            ]
        };
        let logical_status = (status_width / self.scale + 40.).max(104.);
        // Preserve DPI-sized controls when wrapping suffices; compact only on tiny work areas.
        let mut s = self.scale.min(self.work.width / 80.);
        let (status_width, width, height, mut buttons, mut separators) = loop {
            let available = self.work.width - 8. * s;
            let status_width = (logical_status * s).min(available - 12. * s);
            let mut x = 6. * s + status_width + 16. * s;
            let mut separators = vec![x - 8. * s];
            let mut buttons = Vec::new();
            for &control in controls {
                if control == RecordingControl::Begin {
                    separators.push(x + 4. * s);
                    x += 12. * s;
                }
                let width = if control == RecordingControl::Format {
                    56. * s
                } else {
                    40. * s
                };
                buttons.push((ui_rect(x, 6. * s, width, 40. * s), control));
                x += width + 4. * s;
            }
            let (width, height) = if x + 2. * s <= available {
                (x + 2. * s, 52. * s)
            } else {
                separators.clear();
                let mut x = 6. * s;
                let mut y = 50. * s;
                let mut width = status_width + 12. * s;
                for (button, _) in &mut buttons {
                    if x + button.width + 6. * s > available {
                        x = 6. * s;
                        y += 44. * s;
                    }
                    button.x = x;
                    button.y = y;
                    x += button.width + 4. * s;
                    width = width.max(x + 2. * s);
                }
                (width, y + 46. * s)
            };
            if height + 8. * s <= self.work.height {
                break (status_width, width, height, buttons, separators);
            }
            s *= 0.99 * self.work.height / (height + 8. * s);
        };
        let preferred = self.position.unwrap_or_else(|| {
            let below = self.region.y + self.region.height + 10. * s;
            Point {
                x: self.region.x + self.region.width - width,
                y: if below + height <= self.work.y + self.work.height {
                    below
                } else if self.region.y - height - 10. * s >= self.work.y {
                    self.region.y - height - 10. * s
                } else {
                    self.work.y + self.work.height - height
                },
            }
        });
        let origin = Point {
            x: preferred.x.clamp(
                self.work.x + 4. * s,
                (self.work.x + self.work.width - width - 4. * s).max(self.work.x + 4. * s),
            ),
            y: preferred.y.clamp(
                self.work.y + 4. * s,
                (self.work.y + self.work.height - height - 4. * s).max(self.work.y + 4. * s),
            ),
        };
        for (rect, _) in &mut buttons {
            rect.x += origin.x;
            rect.y += origin.y;
        }
        for x in &mut separators {
            *x += origin.x;
        }
        RecordingToolbarLayout {
            scale: s,
            card: ui_rect(origin.x, origin.y, width, height),
            status: ui_rect(origin.x + 6. * s, origin.y + 10. * s, status_width, 32. * s),
            buttons,
            separators,
        }
    }
    fn control_title(&self, control: RecordingControl) -> String {
        match control {
            RecordingControl::SystemAudio if self.system_audio => "系统声音: 已开启".into(),
            RecordingControl::SystemAudio => "系统声音: 已关闭".into(),
            RecordingControl::Microphone if self.microphone => "麦克风: 已开启".into(),
            RecordingControl::Microphone => "麦克风: 已关闭".into(),
            RecordingControl::Format => format!(
                "导出格式: {} (点击切换)",
                ["MP4", "GIF", "WebP"][self.encode_format as usize],
            ),
            RecordingControl::Begin if self.pending => "正在准备…".into(),
            RecordingControl::Begin => "开始区域录屏".into(),
            RecordingControl::Pause if self.pause_started.is_some() => "继续录屏".into(),
            RecordingControl::Pause => "暂停录屏".into(),
            RecordingControl::Stop if self.pending => "正在保存…".into(),
            RecordingControl::Stop => "完成并保存录屏".into(),
            RecordingControl::Cancel => "取消录屏 (Esc)".into(),
        }
    }
    fn control_enabled(&self, control: RecordingControl) -> bool {
        !self.closed
            && (!self.pending || control == RecordingControl::Cancel)
            && match control {
                RecordingControl::Pause | RecordingControl::Stop => self.active,
                RecordingControl::Cancel => true,
                _ => !self.active,
            }
    }
    fn control_at(&self, point: Point) -> Option<RecordingControl> {
        self.buttons
            .iter()
            .find(|(rect, _)| rect.contains(point))
            .map(|(_, control)| *control)
    }
    fn press_control(&mut self, point: Point) {
        self.pressed = self
            .control_at(point)
            .filter(|control| self.control_enabled(*control));
        self.hovered = self.control_at(point);
    }
    fn release_control(&mut self, point: Point) -> Option<RecordingControl> {
        self.drag = None;
        self.pressed.take().filter(|control| {
            self.control_at(point) == Some(*control) && self.control_enabled(*control)
        })
    }
    fn cancel_pointer(&mut self) -> bool {
        let dragging = self.drag.take().is_some();
        let pressing = self.pressed.take().is_some();
        dragging || pressing
    }
    fn toolbar_canvas(&mut self) -> Result<(UiCanvas, Rect)> {
        let s = self.scale;
        let label = if self.active {
            let seconds = self.elapsed().as_secs();
            format!("{:02}:{:02}", seconds / 60, seconds % 60)
        } else {
            format!(
                "{} × {} px",
                self.region.width as u32, self.region.height as u32
            )
        };
        let text = render_ui_text(&label, 15. * s, true, 0xff1e293b)?;
        let layout = self.toolbar_layout(f64::from(text.width()));
        let s = layout.scale;
        let label_scale =
            ((layout.status.width - 30. * s) / f64::from(text.width())).min(s / self.scale);
        let text = render_ui_text(&label, 15. * self.scale * label_scale, true, 0xff1e293b)?;
        if self.position.is_some() {
            self.position = Some(Point {
                x: layout.card.x,
                y: layout.card.y,
            });
        }
        let mut parts = vec![layout.card];
        let mut tooltips = Vec::new();
        for &(button, control) in &layout.buttons {
            let text = render_ui_text(&self.control_title(control), 16. * s, true, 0xffffffff)?;
            let bounds = recording_tooltip_bounds(&text, button, layout.card, s, self.work);
            parts.push(bounds);
            tooltips.push((control, text, bounds));
        }
        // Reserve every tooltip even when idle, so hover never moves the window or its hit targets.
        let bounds = local_canvas_bounds(&parts, self.work, 6. * s)
            .context("Recording toolbar is outside its monitor")?;
        let offset = |r: Rect| ui_rect(r.x - bounds.x, r.y - bounds.y, r.width, r.height);
        let mut ui = UiCanvas::new(bounds.width as u32, bounds.height as u32)?;
        self.card = offset(layout.card);
        ui.panel_scaled(self.card, 10. * s, s);
        let status = offset(layout.status);
        ui.rounded(status, 7. * s, 0xffe2e8f0, None);
        let radius = if self.active && self.pause_started.is_none() {
            (4. + 0.8 * (self.elapsed().as_secs_f64() * std::f64::consts::PI).sin()) * s
        } else {
            4. * s
        };
        ui.circle(
            status.x + 13. * s,
            status.y + status.height / 2.,
            radius,
            if !self.active {
                0xff1677ff
            } else if self.pause_started.is_some() {
                0xfff59e0b
            } else {
                0xfff5222d
            },
            None,
        );
        ui.centered(
            &text,
            ui_rect(
                status.x + 24. * s,
                status.y,
                status.width - 30. * s,
                status.height,
            ),
        );
        for x in layout.separators {
            ui.line(
                &[
                    (x - bounds.x, self.card.y + 14. * s),
                    (x - bounds.x, self.card.y + 38. * s),
                ],
                0xffcbd5e1,
                s as f32,
            );
        }
        self.buttons = layout
            .buttons
            .iter()
            .map(|&(r, c)| (offset(r), c))
            .collect();
        for &(cell, control) in &self.buttons {
            let enabled = self.control_enabled(control);
            let selected = match control {
                RecordingControl::SystemAudio => self.system_audio,
                RecordingControl::Microphone => self.microphone,
                RecordingControl::Stop => true,
                RecordingControl::Pause => self.pause_started.is_some(),
                _ => false,
            };
            let hovered = self.hovered == Some(control);
            let background = if enabled && hovered && self.pressed == Some(control) {
                Some(0xffcbd5e1)
            } else if enabled && hovered {
                Some(0xffe2e8f0)
            } else if control == RecordingControl::Begin {
                Some(0xfffee2e2)
            } else if selected {
                Some(0xffdbeafe)
            } else if control == RecordingControl::Format {
                Some(0xffe2e8f0)
            } else {
                None
            };
            if let Some(color) = background {
                let background_rect = if control == RecordingControl::Format {
                    ui_rect(cell.x, cell.y + 2. * s, cell.width, 36. * s)
                } else {
                    cell
                };
                ui.rounded(background_rect, 6. * s, color, None);
            }
            let color = if !enabled {
                0xffcbd5e1
            } else if control == RecordingControl::Begin {
                0xfff5222d
            } else if selected {
                0xff1677ff
            } else {
                0xff334155
            };
            if control == RecordingControl::Format {
                ui.centered(
                    &render_ui_text(
                        ["MP4", "GIF", "WebP"][self.encode_format as usize],
                        14. * s,
                        true,
                        if enabled { 0xff1e293b } else { 0xff94a3b8 },
                    )?,
                    cell,
                );
            } else {
                self.control_icon(&mut ui, control, cell.x + 8. * s, cell.y + 8. * s, color, s);
            }
        }
        if let Some((_, text, rect)) = tooltips
            .iter()
            .find(|(control, _, _)| self.hovered == Some(*control))
            && self.drag.is_none()
        {
            ui.tooltip_box(text, offset(*rect), s);
        }
        Ok((ui, bounds))
    }
    fn control_icon(
        &self,
        ui: &mut UiCanvas,
        action: RecordingControl,
        x: f64,
        y: f64,
        color: u32,
        s: f64,
    ) {
        let line = |ui: &mut UiCanvas, points: &[(f64, f64)]| {
            ui.line(
                &points
                    .iter()
                    .map(|(a, b)| (x + a * s, y + b * s))
                    .collect::<Vec<_>>(),
                color,
                2.1 * s as f32,
            );
        };
        match action {
            RecordingControl::Begin => ui.circle(x + 12. * s, y + 12. * s, 7. * s, color, None),
            RecordingControl::Cancel => ui.icon_scaled(ToolbarIcon::Cancel, x, y, s, color),
            RecordingControl::Stop => ui.rounded(
                ui_rect(x + 5. * s, y + 5. * s, 14. * s, 14. * s),
                2. * s,
                color,
                None,
            ),
            RecordingControl::Pause if self.pause_started.is_some() => {
                let mut path = tiny_skia::PathBuilder::new();
                path.move_to((x + 7. * s) as f32, (y + 4. * s) as f32);
                path.line_to((x + 20. * s) as f32, (y + 12. * s) as f32);
                path.line_to((x + 7. * s) as f32, (y + 20. * s) as f32);
                path.close();
                if let Some(path) = path.finish() {
                    ui.path(path, color, None);
                }
            }
            RecordingControl::Pause => {
                for dx in [6., 14.] {
                    ui.rounded(
                        ui_rect(x + dx * s, y + 5. * s, 4. * s, 14. * s),
                        s,
                        color,
                        None,
                    );
                }
            }
            RecordingControl::SystemAudio => {
                line(
                    ui,
                    &[
                        (3., 9.),
                        (7., 9.),
                        (12., 5.),
                        (12., 19.),
                        (7., 15.),
                        (3., 15.),
                        (3., 9.),
                    ],
                );
                if self.system_audio {
                    line(ui, &[(16., 8.), (18., 12.), (16., 16.)]);
                    line(ui, &[(19., 5.), (22., 12.), (19., 19.)]);
                } else {
                    line(ui, &[(3., 3.), (21., 21.)]);
                }
            }
            RecordingControl::Microphone => {
                ui.rounded(
                    ui_rect(x + 9. * s, y + 3. * s, 6. * s, 12. * s),
                    3. * s,
                    color,
                    Some(2.1 * s as f32),
                );
                line(
                    ui,
                    &[(5., 11.), (6., 16.), (12., 19.), (18., 16.), (19., 11.)],
                );
                line(ui, &[(12., 19.), (12., 22.)]);
                if !self.microphone {
                    line(ui, &[(3., 3.), (21., 21.)]);
                }
            }
            RecordingControl::Format => {}
        }
    }
    fn activate(&mut self, control: RecordingControl) -> Result<()> {
        if !self.control_enabled(control) {
            return Ok(());
        }
        match control {
            RecordingControl::SystemAudio => self.system_audio = !self.system_audio,
            RecordingControl::Microphone => self.microphone = !self.microphone,
            RecordingControl::Format => self.encode_format = (self.encode_format + 1) % 3,
            RecordingControl::Begin => {
                self.pending = true;
                self.emit(crate::VisionEvent::RecordBegin {
                    region: self.region,
                    system_audio: self.system_audio,
                    microphone: self.microphone,
                    encode_format: self.encode_format,
                });
            }
            RecordingControl::Pause => {
                if let Some(start) = self.pause_started.take() {
                    self.paused_elapsed += start.elapsed();
                } else {
                    self.pause_started = Some(Instant::now());
                }
                self.emit(crate::VisionEvent::RecordPause(
                    self.pause_started.is_some(),
                ));
            }
            RecordingControl::Stop => {
                self.pending = true;
                self.emit(crate::VisionEvent::RecordStop);
            }
            RecordingControl::Cancel => {
                self.closed = true;
                self.cancel_pointer();
                self.hovered = None;
                self.emit(crate::VisionEvent::RecordCancel);
                unsafe {
                    let _ = KillTimer(Some(self.toolbar), 1);
                    let _ = ShowWindow(self.frame, SW_HIDE);
                    let _ = ShowWindow(self.toolbar, SW_HIDE);
                }
                return Ok(());
            }
        }
        self.draw_toolbar()
    }
}

unsafe extern "system" fn recording_hud_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<RecordingHudState>;
        if ptr.is_null() {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        let Ok(mut state) = (*ptr).try_borrow_mut() else {
            return DefWindowProcW(hwnd, message, wparam, lparam);
        };
        if hwnd == state.frame {
            return match message {
                WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
                WM_MOUSEACTIVATE => LRESULT(MA_NOACTIVATE as isize),
                _ => DefWindowProcW(hwnd, message, wparam, lparam),
            };
        }
        if state.closed {
            drop(state);
            return DefWindowProcW(hwnd, message, wparam, lparam);
        }
        if message == WM_NCHITTEST {
            let mut point = POINT {
                x: lparam.0 as u16 as i16 as i32,
                y: (lparam.0 >> 16) as u16 as i16 as i32,
            };
            let _ = ScreenToClient(hwnd, &mut point);
            return LRESULT(
                if state.card.contains(Point {
                    x: f64::from(point.x),
                    y: f64::from(point.y),
                }) {
                    HTCLIENT as isize
                } else {
                    HTTRANSPARENT as isize
                },
            );
        }
        let point = Point {
            x: (lparam.0 as u16 as i16) as f64,
            y: ((lparam.0 >> 16) as u16 as i16) as f64,
        };
        let mut release_capture = false;
        let result = (|| -> Result<bool> {
            match message {
                WM_TIMER if wparam.0 == 1 => {
                    if !state.closed {
                        state.draw_toolbar()?;
                    }
                }
                WM_PAINT => {
                    let mut paint = PAINTSTRUCT::default();
                    BeginPaint(hwnd, &mut paint);
                    let result = state.draw_toolbar();
                    let _ = EndPaint(hwnd, &paint);
                    result?;
                }
                WM_LBUTTONDOWN => {
                    if !state.card.contains(point) {
                        return Ok(true);
                    }
                    let _ = SetForegroundWindow(hwnd);
                    let _ = SetFocus(Some(hwnd));
                    state.press_control(point);
                    if state.control_at(point).is_none() {
                        let mut cursor = POINT::default();
                        let mut rect = RECT::default();
                        GetCursorPos(&mut cursor)?;
                        GetWindowRect(hwnd, &mut rect)?;
                        state.drag = Some((
                            cursor,
                            Point {
                                x: f64::from(rect.left) + state.card.x,
                                y: f64::from(rect.top) + state.card.y,
                            },
                        ));
                    }
                    SetCapture(hwnd);
                    state.draw_toolbar()?;
                }
                WM_MOUSEMOVE => {
                    let mut track = TRACKMOUSEEVENT {
                        cbSize: size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut track);
                    if let Some((start, origin)) = state.drag {
                        let mut cursor = POINT::default();
                        GetCursorPos(&mut cursor)?;
                        let position = Point {
                            x: origin.x + f64::from(cursor.x - start.x),
                            y: origin.y + f64::from(cursor.y - start.y),
                        };
                        state.position = Some(position);
                        SetWindowPos(
                            hwnd,
                            None,
                            (position.x - state.card.x).round() as i32,
                            (position.y - state.card.y).round() as i32,
                            0,
                            0,
                            SWP_NOACTIVATE | SWP_NOSIZE | SWP_NOZORDER,
                        )?;
                        state.hovered = None;
                        state.draw_toolbar()?;
                    } else {
                        let hovered = state.control_at(point);
                        if hovered != state.hovered {
                            state.hovered = hovered;
                            state.draw_toolbar()?;
                        }
                    }
                }
                WM_MOUSELEAVE => {
                    if state.hovered.take().is_some() {
                        state.draw_toolbar()?;
                    }
                }
                WM_SETCURSOR => {
                    let cursor = if state
                        .hovered
                        .is_some_and(|control| state.control_enabled(control))
                    {
                        IDC_HAND
                    } else {
                        IDC_ARROW
                    };
                    SetCursor(Some(LoadCursorW(None, cursor)?));
                }
                WM_LBUTTONUP => {
                    release_capture = true;
                    if let Some(action) = state.release_control(point) {
                        state.activate(action)?;
                    } else {
                        state.draw_toolbar()?;
                    }
                }
                WM_CANCELMODE | WM_CAPTURECHANGED => {
                    let changed = state.cancel_pointer();
                    release_capture = message == WM_CANCELMODE;
                    if changed {
                        state.draw_toolbar()?;
                    }
                }
                WM_KEYDOWN if wparam.0 == VK_ESCAPE.0 as usize => {
                    release_capture = true;
                    state.activate(RecordingControl::Cancel)?;
                }
                WM_CLOSE => {
                    release_capture = true;
                    state.activate(RecordingControl::Cancel)?;
                }
                WM_ERASEBKGND | WM_MOUSEACTIVATE => {}
                _ => return Ok(false),
            }
            Ok(true)
        })();
        let handled = match result {
            Ok(handled) => handled,
            Err(error) => {
                state.emit(crate::VisionEvent::Error(format!(
                    "Recording controls: {error:#}"
                )));
                true
            }
        };
        drop(state);
        if release_capture && GetCapture() == hwnd {
            let _ = ReleaseCapture();
        }
        match message {
            WM_MOUSEACTIVATE => LRESULT(MA_ACTIVATE as isize),
            WM_ERASEBKGND => LRESULT(1),
            _ if handled => LRESULT(0),
            _ => DefWindowProcW(hwnd, message, wparam, lparam),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{cell::Cell, collections::VecDeque};
    use windows::Win32::UI::WindowsAndMessaging::{IsWindowVisible, WM_SHOWWINDOW};

    #[test]
    fn stream_transfers_each_new_frame_without_copying_pixels() {
        let stream = CaptureStream {
            frame: Arc::new(Mutex::new(None)),
            changed: Arc::new(AtomicBool::new(false)),
            stop: Arc::new(AtomicBool::new(false)),
            worker: None,
            error: Arc::new(Mutex::new(None)),
            wake: Arc::new(Mutex::new(None)),
        };
        assert!(stream.latest_timed().is_none());
        for timestamp in [123, 456] {
            let image = CapturedImage {
                width: 2,
                height: 1,
                pixels: vec![17; 8],
            };
            let pixels = image.pixels.as_ptr();
            *stream.frame.lock().unwrap() = Some((timestamp, image));
            stream.changed.store(true, Ordering::Release);

            let (received_at, received) = stream.latest_timed().unwrap();
            assert_eq!(received_at, timestamp);
            assert_eq!(received.pixels.as_ptr(), pixels);
            assert_eq!(received.pixels, [17; 8]);
            assert!(stream.frame.lock().unwrap().is_none());
            assert!(stream.latest().is_none());
        }
    }

    #[test]
    fn staging_map_retries_only_gpu_busy_with_one_blocking_attempt() {
        let mut flags = Vec::new();
        let result = map_staging_read(|flag| {
            flags.push(flag);
            if flag != 0 {
                Err(windows::core::Error::from_hresult(
                    DXGI_ERROR_WAS_STILL_DRAWING,
                ))
            } else {
                Ok(())
            }
        });
        assert!(result.is_ok());
        assert_eq!(flags, [D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, 0]);

        flags.clear();
        let error = map_staging_read(|flag| {
            flags.push(flag);
            Err(windows::core::Error::from_hresult(
                DXGI_ERROR_WAS_STILL_DRAWING,
            ))
        })
        .unwrap_err();
        assert_eq!(error.code(), DXGI_ERROR_WAS_STILL_DRAWING);
        assert_eq!(flags, [D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32, 0]);
    }

    #[test]
    fn staging_map_success_and_non_busy_errors_never_block_or_retry() {
        let mut flags = Vec::new();
        map_staging_read(|flag| {
            flags.push(flag);
            Ok(())
        })
        .unwrap();
        assert_eq!(flags, [D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32]);

        flags.clear();
        let error = map_staging_read(|flag| {
            flags.push(flag);
            Err(windows::core::Error::from_hresult(
                DXGI_ERROR_DEVICE_REMOVED,
            ))
        })
        .unwrap_err();
        assert_eq!(error.code(), DXGI_ERROR_DEVICE_REMOVED);
        assert_eq!(flags, [D3D11_MAP_FLAG_DO_NOT_WAIT.0 as u32]);
    }

    #[test]
    fn static_capture_releases_and_drops_every_queued_frame_before_waiting() -> Result<()> {
        struct Frame {
            id: u32,
            log: Rc<RefCell<Vec<(&'static str, u32)>>>,
        }
        impl Drop for Frame {
            fn drop(&mut self) {
                self.log.borrow_mut().push(("drop", self.id));
            }
        }
        let log = Rc::new(RefCell::new(Vec::new()));
        let mut queued: VecDeque<_> = (1..=3)
            .map(|id| Frame {
                id,
                log: log.clone(),
            })
            .collect();
        let image = drain_then_capture(
            &mut queued,
            |queued| {
                let frame = queued.pop_front();
                log.borrow_mut()
                    .push(("take", frame.as_ref().map_or(0, |frame| frame.id)));
                Ok(frame)
            },
            |frame| {
                log.borrow_mut().push(("close", frame.id));
                Ok(())
            },
            |queued| {
                assert!(queued.is_empty());
                log.borrow_mut().push(("start", 4));
                Ok(())
            },
            |queued| {
                assert!(queued.is_empty());
                log.borrow_mut().push(("wait", 4));
                Ok(4)
            },
        )?;
        assert_eq!(image, 4);
        assert_eq!(
            *log.borrow(),
            [
                ("take", 1),
                ("close", 1),
                ("drop", 1),
                ("take", 2),
                ("close", 2),
                ("drop", 2),
                ("take", 3),
                ("close", 3),
                ("drop", 3),
                ("take", 0),
                ("start", 4),
                ("wait", 4),
            ]
        );
        Ok(())
    }

    #[test]
    fn static_capture_starts_after_drain_even_when_frame_content_is_unchanged() -> Result<()> {
        for stale in [
            vec![],
            vec![(1, "unchanged pixels"), (2, "unchanged pixels")],
        ] {
            let stale_count = stale.len();
            let mut queued = VecDeque::from(stale);
            let released = Cell::new(0);
            let starts = Cell::new(0);
            let frame = drain_then_capture(
                &mut queued,
                |queued| Ok(queued.pop_front()),
                |_| {
                    released.set(released.get() + 1);
                    Ok(())
                },
                |queued| {
                    assert!(queued.is_empty());
                    starts.set(starts.get() + 1);
                    queued.push_back((3, "unchanged pixels"));
                    Ok(())
                },
                |queued| {
                    queued
                        .pop_front()
                        .context("Initial session frame was discarded")
                },
            )?;
            assert_eq!(frame, (3, "unchanged pixels"));
            assert_eq!(released.get(), stale_count);
            assert_eq!(starts.get(), 1);
        }
        Ok(())
    }

    #[test]
    fn static_capture_drain_errors_prevent_waiting_for_a_new_frame() {
        let waited = Cell::new(false);
        let released = Cell::new(false);
        let started = Cell::new(false);
        let take_error = drain_then_capture(
            &mut (),
            |_| Err::<Option<()>, _>(anyhow!("Frame pool closed")),
            |_| {
                released.set(true);
                Ok(())
            },
            |_| {
                started.set(true);
                Ok(())
            },
            |_| {
                waited.set(true);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(take_error.to_string(), "Frame pool closed");
        assert!(!released.get());
        assert!(!started.get());
        assert!(!waited.get());

        let mut queued = VecDeque::from([1, 2]);
        let release_error = drain_then_capture(
            &mut queued,
            |queued| Ok(queued.pop_front()),
            |_| Err(anyhow!("Frame close failed")),
            |_| {
                started.set(true);
                Ok(())
            },
            |_| {
                waited.set(true);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(release_error.to_string(), "Frame close failed");
        assert_eq!(queued, VecDeque::from([2]));
        assert!(!started.get());
        assert!(!waited.get());

        let start_error = drain_then_capture(
            &mut (),
            |_| Ok(None::<()>),
            |_| Ok(()),
            |_| Err(anyhow!("Capture session start failed")),
            |_| {
                waited.set(true);
                Ok(())
            },
        )
        .unwrap_err();
        assert_eq!(start_error.to_string(), "Capture session start failed");
        assert!(!waited.get());
    }

    thread_local! {
        static HIDE_BORROWABLE: Cell<Option<bool>> = const { Cell::new(None) };
    }

    unsafe extern "system" fn test_window_proc(
        hwnd: HWND,
        message: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        unsafe {
            if message == WM_SHOWWINDOW && wparam.0 == 0 {
                let state = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const RefCell<OverlayState>;
                if let Some(state) = state.as_ref() {
                    HIDE_BORROWABLE.set(Some(state.try_borrow_mut().is_ok()));
                }
            }
            DefWindowProcW(hwnd, message, wparam, lparam)
        }
    }

    struct TestWindow(HWND);
    impl Drop for TestWindow {
        fn drop(&mut self) {
            unsafe {
                SetWindowLongPtrW(self.0, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.0);
            }
        }
    }

    #[test]
    fn longshot_region_uses_physical_coordinates_and_leaves_composition_intact() {
        let monitor = ui_rect(-1920., 100., 1920., 1080.);
        let area = longshot_box(ui_rect(-1800., 140., 800., 600.), monitor).unwrap();
        assert_eq!(
            (area.left, area.top, area.right, area.bottom),
            (120, 40, 920, 640)
        );
        assert_eq!((area.front, area.back), (0, 1));
        assert!(longshot_box(ui_rect(-50., 140., 800., 600.), monitor).is_none());
        assert!(longshot_box(ui_rect(-730.5, 140., 200., 100.), monitor).is_none());
    }

    #[test]
    fn longshot_handoff_only_needs_the_selected_rect() -> Result<()> {
        let desktop = virtual_desktop();
        let rect = ui_rect(desktop.x, desktop.y, 40., 30.);
        let mut state = test_state(rect);
        state.selection = Some(rect);
        state.monitors.clear();
        state.finish(CaptureAction::Longshot)?;
        assert!(
            matches!(state.events.as_slice(), [CaptureEvent::LongshotRegion(area)] if *area == rect)
        );
        assert!(state.finished);
        Ok(())
    }

    fn test_state(rect: Rect) -> OverlayState {
        OverlayState {
            windows: Vec::new(),
            snapshots: Vec::new(),
            monitors: vec![(
                Monitor {
                    handle: 0,
                    bounds: rect,
                    dpi: 96,
                    name: String::new(),
                    hdr: false,
                },
                Arc::new(CapturedImage {
                    width: rect.width as u32,
                    height: rect.height as u32,
                    pixels: vec![17; (rect.width * rect.height) as usize * 4],
                }),
            )],
            selection: Some(rect),
            origin: None,
            cursor: Point::default(),
            shape: SelectionShape::default(),
            hierarchy: Vec::new(),
            default_level: 0,
            level: 0,
            window_trees: HashMap::new(),
            generation: 0,
            probe: UiaProbe {
                request: Arc::new((Mutex::new(None), std::sync::Condvar::new())),
                stop: Arc::new(AtomicBool::new(false)),
                results: mpsc::channel().1,
            },
            events: Vec::new(),
            finished: false,
            longshot_on_release: false,
            had_menu: false,
            wake: None,
            passive: false,
            mask: 0,
            color_format: 0,
            smart: false,
            toolbar: CaptureToolbarConfig::default(),
            default_mosaic: MosaicSettings::default(),
            editing: CaptureEditor::default(),
            preview_epoch: 0,
            privacy: PrivacySession::default(),
        }
    }

    fn center(rect: Rect) -> Point {
        Point {
            x: rect.x + rect.width / 2.,
            y: rect.y + rect.height / 2.,
        }
    }

    fn pointer_lparam(point: Point) -> LPARAM {
        LPARAM(((point.x as i32 as u16 as u32) | ((point.y as i32 as u16 as u32) << 16)) as isize)
    }

    #[test]
    fn mark_drag_uses_capture_coordinates_and_commits_one_undo_step() {
        let desktop = ui_rect(-200., -200., 400., 400.);
        let mut state = test_state(desktop);
        state.enter_editing(desktop);
        state.editing.tool = Some(ToolbarIcon::Pen);
        let style = MarkStyle {
            argb: COLORS[1],
            fill: true,
            width: 8.,
            ..Default::default()
        };
        let bounds = ui_rect(40., 40., 120., 80.);
        let id = state
            .editing
            .scene
            .add(MarkKind::Rectangle { bounds }, style.clone());
        state.editing.scene.clear_selection();
        let start = Point { x: -100., y: -120. };
        assert_eq!(state.mark_cursor(start), Some(IDC_SIZEALL));
        assert!(state.begin_mark_drag(start));
        assert_eq!(state.editing.style, style);
        assert_eq!(state.editing.tool, Some(ToolbarIcon::Pen));
        state.drag_mark(Point { x: -90., y: -100. });
        state.drag_mark(Point { x: -75., y: -90. });
        state.commit_mark_drag();
        state.commit_mark_drag();
        assert_eq!(
            state.editing.scene.mark(id).unwrap().bounds(),
            ui_rect(65., 70., 120., 80.)
        );
        assert_eq!(state.selection, Some(desktop));
        assert!(state.editing.scene.undo());
        assert_eq!(state.editing.scene.mark(id).unwrap().bounds(), bounds);
        assert!(state.editing.scene.undo());
        assert!(state.editing.scene.marks().is_empty());
    }

    #[test]
    fn selected_mark_handles_win_over_newer_marks_and_capture_edges() {
        let desktop = ui_rect(-100., -100., 300., 300.);
        let mut state = test_state(desktop);
        state.enter_editing(desktop);
        let bounds = ui_rect(0., 0., 80., 60.);
        let id = state.editing.scene.add(
            MarkKind::Rectangle { bounds },
            MarkStyle {
                fill: true,
                ..Default::default()
            },
        );
        state.editing.scene.add(
            MarkKind::Rectangle {
                bounds: ui_rect(0., 0., 20., 20.),
            },
            MarkStyle::default(),
        );
        assert_eq!(
            state.editing.scene.select(Point { x: 60., y: 40. }, 8.),
            Some(id)
        );
        let point = Point { x: -100., y: -100. };
        assert_eq!(state.handle_at(point), Some(0));
        assert_eq!(state.mark_cursor(point), Some(IDC_SIZENWSE));
        assert!(state.begin_mark_drag(point));
        assert_eq!(state.editing.scene.selected(), Some(id));
        state.drag_mark(Point { x: -90., y: -80. });
        state.commit_mark_drag();
        assert_eq!(
            state.editing.scene.mark(id).unwrap().bounds(),
            ui_rect(10., 20., 70., 40.)
        );
        assert_eq!(state.selection, Some(desktop));
        assert!(state.editing.scene.undo());
        assert_eq!(state.editing.scene.mark(id).unwrap().bounds(), bounds);
    }

    #[test]
    fn unselected_arrow_endpoint_resizes_and_cancel_restores_without_history() {
        let desktop = ui_rect(0., 0., 300., 300.);
        let mut state = test_state(desktop);
        state.enter_editing(desktop);
        let points = vec![Point { x: 30., y: 30. }, Point { x: 130., y: 60. }];
        let id = state.editing.scene.add(
            MarkKind::Arrow {
                points: points.clone(),
                comment: None,
            },
            MarkStyle::default(),
        );
        state.editing.scene.clear_selection();
        assert!(state.begin_mark_drag(points[1]));
        assert_eq!(state.mark_cursor(points[1]), Some(IDC_SIZEALL));
        state.drag_mark(Point { x: 160., y: 100. });
        assert_eq!(
            state.editing.scene.mark(id).unwrap().points().unwrap(),
            [points[0], Point { x: 160., y: 100. }]
        );
        state.cancel_pointer();
        assert!(state.editing.mark_drag.is_none());
        assert_eq!(
            state.editing.scene.mark(id).unwrap().points().unwrap(),
            points
        );
        assert!(state.editing.scene.undo());
        assert!(state.editing.scene.marks().is_empty());
    }

    #[test]
    fn blank_canvas_and_eraser_clear_object_selection_without_editing() {
        let desktop = ui_rect(0., 0., 300., 300.);
        let mut state = test_state(desktop);
        state.enter_editing(desktop);
        let bounds = ui_rect(20., 20., 80., 60.);
        let id = state
            .editing
            .scene
            .add(MarkKind::Rectangle { bounds }, MarkStyle::default());
        assert!(!state.begin_mark_drag(Point { x: 200., y: 200. }));
        assert!(state.editing.scene.selected().is_none());
        state.editing.scene.select(Point { x: 20., y: 20. }, 8.);
        state.editing.tool = Some(ToolbarIcon::Eraser);
        assert_eq!(state.mark_cursor(Point { x: 20., y: 20. }), None);
        assert!(!state.begin_mark_drag(Point { x: 20., y: 20. }));
        assert!(state.editing.scene.selected().is_none());
        assert!(state.editing.mark_drag.is_none());
        assert_eq!(state.editing.scene.mark(id).unwrap().bounds(), bounds);
    }

    #[test]
    fn selected_object_styles_are_visible_without_a_tool_and_undoable() {
        let desktop = ui_rect(0., 0., 1000., 700.);
        let mut state = test_state(desktop);
        state.selection = Some(ui_rect(100., 100., 400., 200.));
        state.enter_editing(desktop);
        let style = state.editing.style.clone();
        let id = state.editing.scene.add(
            MarkKind::Rectangle {
                bounds: ui_rect(40., 40., 120., 80.),
            },
            style.clone(),
        );
        assert_eq!(state.editing.tool, None);
        let (_, properties) = state.toolbar().unwrap();
        assert_eq!(
            state.style_at(center(state.style_rect(properties, 10))),
            Some(10)
        );
        state.apply_style(9);
        for index in [3, 7, 10] {
            state.apply_style(index);
            assert_eq!(
                state.editing.scene.mark(id).unwrap().style,
                state.editing.style
            );
        }
        let changed = &state.editing.scene.mark(id).unwrap().style;
        assert!(changed.fill);
        assert_eq!(changed.width, 12.);
        assert_eq!(changed.font.size, 12.);
        assert_eq!(changed.argb, COLORS[1]);
        for _ in 0..3 {
            assert!(state.editing.scene.undo());
        }
        assert_eq!(state.editing.scene.mark(id).unwrap().style, style);
        assert!(state.editing.scene.undo());
        assert!(state.editing.scene.marks().is_empty());
    }

    #[test]
    fn longshot_shortcut_supports_select_then_l_and_l_then_select_without_repeat_or_modifiers()
    -> Result<()> {
        let desktop = ui_rect(0., 0., 1000., 700.);
        let history = SelectionHistory::default();
        let previous = ui_rect(10., 10., 120., 80.);
        history.remember(&selected_event(previous, CaptureAction::Copy));

        // Sequence 1: Ctrl+1 -> drag & release -> press L
        let mut state = test_state(desktop);
        state.selection = None;
        state.origin = Some(Point { x: 100., y: 100. });
        state.cursor = Point { x: 360., y: 260. };
        assert_eq!(state.release_selection(desktop), None);
        assert_eq!(state.editing.phase, CapturePhase::Editing);
        assert_eq!(state.selection, Some(ui_rect(100., 100., 260., 160.)));
        assert_eq!(state.longshot_hint_text(), None);
        assert_eq!(
            state.handle_key_down(
                0x4c,
                KeyFlags {
                    repeat: true,
                    ..Default::default()
                },
                desktop,
                &history,
            ),
            None
        );
        for flags in [
            KeyFlags {
                control: true,
                ..Default::default()
            },
            KeyFlags {
                shift: true,
                ..Default::default()
            },
            KeyFlags {
                control: true,
                shift: true,
                ..Default::default()
            },
            KeyFlags {
                alt: true,
                ..Default::default()
            },
        ] {
            assert_eq!(state.handle_key_down(0x4c, flags, desktop, &history), None);
        }
        assert_eq!(
            state.key_down(0x4c, false, false, desktop, &history),
            Some(CaptureKey::Image(CaptureAction::Longshot))
        );
        state.editing.scene.add(
            MarkKind::Text {
                position: Point { x: 20., y: 20. },
                text: "Label".into(),
                angle: 0.,
            },
            MarkStyle::default(),
        );
        // The mark is relative to the selection, while clicks use desktop coordinates.
        assert!(state.edit_text_at(Point { x: 120., y: 120. }));
        assert_eq!(state.key_down(0x4c, false, false, desktop, &history), None);

        // Sequence 2: Ctrl+1 -> press L -> drag & release enters longshot directly
        let hovered = ui_rect(500., 200., 240., 180.);
        let mut armed = test_state(desktop);
        armed.selection = Some(hovered);
        armed.shape = SelectionShape::Rounded { radius: 12. };
        assert!(!is_key_repeat(LPARAM(0)));
        assert!(is_key_repeat(LPARAM(1 << 30)));
        for flags in [
            KeyFlags {
                control: true,
                ..Default::default()
            },
            KeyFlags {
                shift: true,
                ..Default::default()
            },
            KeyFlags {
                control: true,
                shift: true,
                ..Default::default()
            },
            KeyFlags {
                alt: true,
                ..Default::default()
            },
            KeyFlags {
                repeat: true,
                ..Default::default()
            },
        ] {
            assert_eq!(armed.handle_key_down(0x4c, flags, desktop, &history), None);
            assert!(!armed.longshot_on_release);
            assert!(matches!(armed.shape, SelectionShape::Rounded { .. }));
        }
        assert_eq!(
            armed.key_down(0x4c, false, false, desktop, &history),
            Some(CaptureKey::Handled)
        );
        assert!(armed.longshot_on_release);
        assert!(matches!(armed.shape, SelectionShape::Rectangle));
        assert_eq!(armed.editing.phase, CapturePhase::Selecting);
        assert_eq!(armed.selection, Some(hovered));
        assert!(armed.events.is_empty());
        assert!(!armed.finished);
        assert_eq!(armed.longshot_hint_text(), Some(LONGSHOT_SELECT_HINT));
        // Auto-repeat L while selecting must never confirm.
        assert_eq!(
            armed.handle_key_down(
                0x4c,
                KeyFlags {
                    repeat: true,
                    ..Default::default()
                },
                desktop,
                &history,
            ),
            None
        );
        assert_eq!(armed.editing.phase, CapturePhase::Selecting);
        assert!(armed.events.is_empty());
        // Esc still cancels after arming longshot.
        assert_eq!(
            armed.key_down(VK_ESCAPE.0, false, false, desktop, &history),
            Some(CaptureKey::Cancel)
        );

        armed.origin = Some(Point { x: 40., y: 50. });
        armed.cursor = Point { x: 240., y: 200. };
        assert_eq!(
            armed.release_selection(desktop),
            Some(CaptureAction::Longshot)
        );
        assert_eq!(armed.editing.phase, CapturePhase::Editing);
        assert_eq!(armed.selection, Some(ui_rect(40., 50., 200., 150.)));
        assert_eq!(armed.longshot_hint_text(), None);

        // Status hint paints onto the overlay frame without polluting the captured image.
        let virtual_bounds = virtual_desktop();
        let monitor_rect = ui_rect(
            virtual_bounds.x,
            virtual_bounds.y,
            virtual_bounds.width.clamp(1., 600.),
            virtual_bounds.height.clamp(1., 400.),
        );
        let mut paint_state = test_state(monitor_rect);
        paint_state.selection = None;
        paint_state.longshot_on_release = true;
        let mut frame = CapturedImage {
            width: monitor_rect.width as u32,
            height: monitor_rect.height as u32,
            pixels: vec![0; (monitor_rect.width * monitor_rect.height) as usize * 4],
        };
        paint_state.paint_controls(&mut frame, monitor_rect)?;
        if monitor_rect.width >= 320. && monitor_rect.height >= 80. {
            assert!(frame.pixels.iter().any(|&channel| channel != 0));
        }
        paint_state.selection = Some(monitor_rect);
        let (captured, _) = paint_state.selection_image(false)?;
        assert!(captured.pixels.iter().all(|&channel| channel == 17));
        Ok(())
    }

    #[test]
    fn object_keyboard_edits_precede_capture_adjustments_and_are_undoable() {
        let desktop = ui_rect(-100., -100., 400., 400.);
        let mut state = test_state(desktop);
        state.enter_editing(desktop);
        let history = SelectionHistory::default();
        let bounds = ui_rect(20., 30., 80., 60.);
        let id = state
            .editing
            .scene
            .add(MarkKind::Rectangle { bounds }, MarkStyle::default());
        state.key_down(VK_RIGHT.0, false, false, desktop, &history);
        state.key_down(VK_DOWN.0, true, true, desktop, &history);
        assert_eq!(
            state.editing.scene.mark(id).unwrap().bounds(),
            ui_rect(21., 40., 80., 60.)
        );
        assert_eq!(state.selection, Some(desktop));
        for key in [VK_DELETE.0, VK_BACK.0] {
            state.key_down(key, false, false, desktop, &history);
            assert!(state.editing.scene.marks().is_empty());
            assert!(state.editing.scene.undo());
            assert_eq!(
                state.editing.scene.select(Point { x: 21., y: 40. }, 8.),
                Some(id)
            );
        }
        assert!(state.editing.scene.undo());
        assert!(state.editing.scene.undo());
        assert_eq!(state.editing.scene.mark(id).unwrap().bounds(), bounds);
    }

    #[test]
    fn rounded_annotations_are_single_objects_for_filled_and_outline_styles() {
        for fill in [false, true] {
            let mut state = test_state(ui_rect(0., 0., 300., 300.));
            state.editing.tool = Some(ToolbarIcon::Rounded);
            state.editing.style.fill = fill;
            state.editing.points = vec![Point { x: 10., y: 20. }, Point { x: 110., y: 80. }];
            state.commit_mark();
            assert_eq!(state.editing.scene.marks().len(), 1);
            let mark = state.editing.scene.selected_mark().unwrap();
            assert_eq!(
                mark.kind,
                MarkKind::RoundedRectangle {
                    bounds: ui_rect(10., 20., 100., 60.),
                    radius: 12.,
                }
            );
            assert_eq!(mark.style.fill, fill);
            assert!(state.editing.scene.undo());
            assert!(state.editing.scene.marks().is_empty());
        }
    }

    #[test]
    fn existing_text_and_arrow_comments_open_for_editing_without_new_marks() {
        let mut state = test_state(ui_rect(-100., -100., 300., 300.));
        let text = state.editing.scene.add(
            MarkKind::Text {
                position: Point { x: 20., y: 20. },
                text: "Label".into(),
                angle: 0.,
            },
            MarkStyle::default(),
        );
        let arrow = state.editing.scene.add(
            MarkKind::Arrow {
                points: vec![Point { x: 20., y: 150. }, Point { x: 180., y: 150. }],
                comment: None,
            },
            MarkStyle::default(),
        );
        assert!(state.edit_text_at(Point { x: -80., y: -80. }));
        let editor = state.editing.text.as_ref().unwrap();
        assert_eq!(editor.mark_id, text);
        assert_eq!(editor.preview().text, "Label");
        state.commit_text();
        assert!(state.edit_text_at(Point { x: 0., y: 50. }));
        assert_eq!(state.editing.text.as_ref().unwrap().mark_id, arrow);
        state.commit_text();
        assert_eq!(state.editing.scene.marks().len(), 2);
        assert!(!state.edit_text_at(Point { x: 180., y: 180. }));
    }

    fn test_typed_tree(nodes: &[(Rect, Option<usize>, NodeKind)]) -> WindowTree<()> {
        WindowTree {
            nodes: nodes
                .iter()
                .enumerate()
                .map(|(index, &(bounds, parent, kind))| CachedNode {
                    element: (),
                    bounds,
                    parent,
                    kind,
                    children: Some(
                        nodes
                            .iter()
                            .enumerate()
                            .filter_map(|(child, &(_, parent, _))| {
                                (parent == Some(index)).then_some(child)
                            })
                            .collect(),
                    ),
                })
                .collect(),
            revision: 0,
        }
    }

    fn test_tree(nodes: &[(Rect, Option<usize>, bool)]) -> WindowTree<()> {
        let typed: Vec<_> = nodes
            .iter()
            .map(|&(bounds, parent, structural)| {
                (
                    bounds,
                    parent,
                    if structural {
                        NodeKind::Structural
                    } else {
                        NodeKind::Other
                    },
                )
            })
            .collect();
        test_typed_tree(&typed)
    }

    #[test]
    fn later_overlay_branch_blocks_smaller_background_elements() {
        let bounds = ui_rect(-1000., -200., 800., 600.);
        let background = ui_rect(-1000., -200., 800., 550.);
        let small = ui_rect(-660., 60., 24., 24.);
        let overlay = ui_rect(-900., -100., 600., 400.);
        let image = ui_rect(-800., 0., 400., 200.);
        let mut tree = test_tree(&[
            (bounds, None, false),
            (background, Some(0), true),
            (overlay, Some(0), true),
            (small, Some(1), false),
            (image, Some(2), false),
        ]);
        for point in [Point { x: -650., y: 70. }, Point { x: -620., y: 90. }] {
            let mut visited = Vec::new();
            assert_eq!(
                tree.query(point, |_, current| {
                    visited.push(current);
                    true
                }),
                vec![image, overlay, bounds],
            );
            assert_eq!(visited, vec![0, 2, 4]);
        }
    }

    #[test]
    fn full_size_structural_layers_backtrack_to_real_content() {
        let bounds = ui_rect(0., 0., 800., 600.);
        let content = ui_rect(100., 100., 500., 350.);
        let button = ui_rect(200., 200., 80., 40.);
        let outside = ui_rect(700., 500., 50., 50.);
        let mut tree = test_tree(&[
            (bounds, None, false),
            (content, Some(0), true),
            (bounds, Some(0), true),
            (bounds, Some(0), true),
            (button, Some(1), false),
            (bounds, Some(3), true),
            (outside, Some(5), false),
        ]);
        let mut visited = Vec::new();
        assert_eq!(
            tree.query(center(button), |_, current| {
                visited.push(current);
                true
            }),
            vec![button, content, bounds],
        );
        assert_eq!(visited, vec![0, 3, 5, 2, 1, 4]);
    }

    #[test]
    fn independent_overlay_and_full_size_controls_never_expose_earlier_siblings() {
        let bounds = ui_rect(0., 0., 800., 600.);
        let small = ui_rect(200., 200., 24., 24.);
        let overlay = ui_rect(100., 100., 500., 350.);
        for (front, structural) in [(overlay, true), (bounds, false)] {
            let mut tree = test_tree(&[
                (bounds, None, false),
                (small, Some(0), false),
                (front, Some(0), structural),
                (front, Some(2), true),
            ]);
            let mut visited = Vec::new();
            let expected = if front == bounds {
                vec![bounds]
            } else {
                vec![front, bounds]
            };
            assert_eq!(
                tree.query(center(small), |_, current| {
                    visited.push(current);
                    true
                }),
                expected,
            );
            assert_eq!(visited, vec![0, 2, 3]);
        }
    }

    #[test]
    fn hit_path_omits_layout_duplicates_and_tiny_fragments_without_changing_branch() {
        let bounds = ui_rect(0., 0., 800., 600.);
        let panel = ui_rect(100., 100., 500., 350.);
        let element = ui_rect(200., 200., 16., 16.);
        let fragment = ui_rect(201., 201., 8., 8.);
        let mut tree = test_tree(&[
            (bounds, None, false),
            (bounds, Some(0), true),
            (panel, Some(1), true),
            (panel, Some(2), true),
            (element, Some(3), false),
            (fragment, Some(4), false),
        ]);
        assert_eq!(
            tree.query(center(fragment), |_, _| true),
            vec![element, panel, bounds],
        );
    }

    #[test]
    fn query_stops_on_incomplete_loading_without_backtracking_through_overlay() {
        let bounds = ui_rect(0., 0., 800., 600.);
        let small = ui_rect(200., 200., 24., 24.);
        let mut tree = test_tree(&[
            (bounds, None, false),
            (small, Some(0), false),
            (bounds, Some(0), true),
        ]);
        tree.nodes[2].children = None;
        assert_eq!(
            tree.query(center(small), |_, current| current != 2),
            vec![bounds],
        );
        assert!(tree.nodes[2].children.is_none());
    }

    #[test]
    fn query_limits_deep_provider_trees_to_eighty_steps() {
        let bounds = ui_rect(0., 0., 800., 600.);
        let panel = ui_rect(100., 100., 500., 350.);
        let mut nodes = vec![(bounds, None, false)];
        nodes.extend((1..100).map(|index| (panel, Some(index - 1), true)));
        let mut tree = test_tree(&nodes);
        let mut steps = 0;
        assert_eq!(
            tree.query(center(panel), |_, _| {
                steps += 1;
                true
            }),
            vec![panel, bounds],
        );
        assert_eq!(steps, 80);
    }

    #[test]
    fn hierarchy_preserves_provider_ancestry_order_and_filters_only_invalid_candidates() {
        let bounds = ui_rect(0., 0., 400., 300.);
        let mut state = test_state(bounds);
        state.cursor = Point { x: 50., y: 50. };
        state.snapshots.push(WindowSnapshot { hwnd: 7, bounds });
        state.editing.probe_window = Some(7);
        // Providers can report children extending beyond a parent's own bounds.
        let deepest = ui_rect(20., 20., 100., 100.);
        let parent = ui_rect(30., 30., 40., 40.);
        let outside = ui_rect(200., 200., 40., 40.);
        let fragment = ui_rect(49., 49., 11., 20.);
        state.set_hierarchy(vec![deepest, deepest, fragment, outside, parent, parent]);
        assert_eq!(state.hierarchy, vec![deepest, parent, bounds]);
        assert_eq!(state.level, 0);
        assert_eq!(state.selection, Some(deepest));

        let minimum = ui_rect(45., 45., 12., 12.);
        state.set_hierarchy(vec![minimum, parent, bounds, bounds]);
        assert_eq!(state.hierarchy, vec![minimum, parent, bounds]);
        state.set_hierarchy(vec![fragment, outside]);
        assert_eq!(state.hierarchy, vec![bounds]);
        assert_eq!(state.selection, Some(bounds));
    }

    #[test]
    fn tab_toggles_deepest_element_and_whole_window_only_while_selecting() {
        let bounds = ui_rect(0., 0., 400., 300.);
        let deepest = ui_rect(20., 20., 40., 40.);
        let parent = ui_rect(10., 10., 200., 200.);
        let mut state = test_state(bounds);
        let history = SelectionHistory::default();
        state.cursor = center(deepest);
        state.set_hierarchy(vec![deepest, parent, bounds]);
        for (shift, expected_level) in [(false, 2), (false, 0), (true, 2), (true, 0)] {
            assert_eq!(
                state.key_down(VK_TAB.0, false, shift, bounds, &history),
                Some(CaptureKey::Handled),
            );
            assert_eq!(state.level, expected_level);
            assert_eq!(state.selection, Some(state.hierarchy[expected_level]));
        }
        state.level = 1;
        state.selection = Some(parent);
        state.key_down(VK_TAB.0, false, false, bounds, &history);
        assert_eq!(state.selection, Some(deepest));
        state.origin = Some(state.cursor);
        state.key_down(VK_TAB.0, false, false, bounds, &history);
        assert_eq!(state.selection, Some(deepest));
        state.origin = None;
        state.editing.phase = CapturePhase::Editing;
        assert_eq!(
            state.key_down(VK_TAB.0, false, false, bounds, &history),
            None
        );
        assert_eq!(state.selection, Some(deepest));

        state.editing.phase = CapturePhase::Selecting;
        state.set_hierarchy(vec![bounds]);
        state.key_down(VK_TAB.0, false, false, bounds, &history);
        assert_eq!(state.selection, Some(bounds));
        state.set_hierarchy(Vec::new());
        state.key_down(VK_TAB.0, false, false, bounds, &history);
        assert_eq!(state.selection, None);
    }

    #[test]
    fn slow_uia_degrades_only_its_window_permanently_after_300ms() {
        let mut health = ProbeHealth::default();
        assert!(health.record(7, Duration::from_millis(300), true));
        assert!(!health.record(7, Duration::from_millis(301), true));
        assert!(!health.record(7, Duration::ZERO, true));
        assert!(health.available(8));
        assert!(!health.record(8, Duration::ZERO, false));
    }

    #[test]
    fn stale_window_bounds_clear_hover_selection_and_cached_candidates() {
        let bounds = ui_rect(-200., -100., 100., 80.);
        assert!(contains_rect(bounds, bounds));
        assert!(contains_rect(ui_rect(-210., -110., 120., 100.), bounds));
        assert!(!contains_rect(ui_rect(-199., -100., 100., 80.), bounds));
        assert!(!contains_rect(ui_rect(-200., -100., 99., 80.), bounds));
        assert!(!contains_rect(Rect::default(), bounds));
        let mut state = test_state(bounds);
        state.snapshots.push(WindowSnapshot { hwnd: 7, bounds });
        state.editing.probe_window = Some(7);
        state.editing.probe_point = Some(state.cursor);
        state.hierarchy.push(bounds);
        assert!(state.apply_probe_result(ProbeResult {
            hwnd: 7,
            point: state.cursor,
            generation: state.generation,
            valid: false,
            rectangles: vec![bounds],
            default_level: 0,
            tree: None,
        }));
        assert!(state.snapshots.is_empty());
        assert!(state.hierarchy.is_empty());
        assert!(state.selection.is_none());
        assert!(state.editing.probe_point.is_none());
        assert!(state.editing.probe_window.is_none());
    }

    #[test]
    fn arrow_keys_move_and_resize_in_physical_pixels_with_desktop_clamping() {
        let desktop = ui_rect(-100., -50., 200., 100.);
        let rect = ui_rect(-90., -40., 30., 20.);
        assert_eq!(
            keyboard_selection(rect, VK_RIGHT.0, false, false, desktop),
            Some(ui_rect(-89., -40., 30., 20.))
        );
        assert_eq!(
            keyboard_selection(rect, VK_DOWN.0, false, true, desktop),
            Some(ui_rect(-90., -30., 30., 20.))
        );
        let corner = ui_rect(-99., -49., 30., 20.);
        assert_eq!(
            keyboard_selection(corner, VK_LEFT.0, false, true, desktop),
            Some(ui_rect(-100., -49., 30., 20.))
        );
        assert_eq!(
            keyboard_selection(corner, VK_UP.0, false, true, desktop),
            Some(ui_rect(-99., -50., 30., 20.))
        );
        let edge = ui_rect(69., 29., 30., 20.);
        assert_eq!(
            keyboard_selection(edge, VK_RIGHT.0, false, true, desktop),
            Some(ui_rect(70., 29., 30., 20.))
        );
        assert_eq!(
            keyboard_selection(edge, VK_DOWN.0, false, true, desktop),
            Some(ui_rect(69., 30., 30., 20.))
        );
        assert_eq!(
            keyboard_selection(rect, VK_RIGHT.0, true, true, desktop),
            Some(ui_rect(-90., -40., 40., 20.))
        );
        assert_eq!(
            keyboard_selection(rect, VK_DOWN.0, true, false, desktop),
            Some(ui_rect(-90., -40., 30., 21.))
        );
        assert_eq!(
            keyboard_selection(edge, VK_RIGHT.0, true, true, desktop),
            Some(ui_rect(69., 29., 31., 20.))
        );
        assert_eq!(
            keyboard_selection(edge, VK_DOWN.0, true, true, desktop),
            Some(ui_rect(69., 29., 30., 21.))
        );
        let tiny = ui_rect(-50., -20., 2., 3.);
        assert_eq!(
            keyboard_selection(tiny, VK_LEFT.0, true, true, desktop),
            Some(ui_rect(-50., -20., 1., 3.))
        );
        assert_eq!(
            keyboard_selection(tiny, VK_UP.0, true, true, desktop),
            Some(ui_rect(-50., -20., 2., 1.))
        );
    }

    #[test]
    fn keyboard_adjustment_locks_hover_and_translates_global_polygon_points() {
        let desktop = ui_rect(-100., -50., 200., 100.);
        let history = SelectionHistory::default();
        let mut state = test_state(desktop);
        let points = vec![
            Point { x: -80., y: -30. },
            Point { x: -60., y: -30. },
            Point { x: -70., y: -10. },
        ];
        state.selection = Some(ui_rect(-80., -30., 20., 20.));
        state.shape = SelectionShape::Polygon(points.clone());
        state.key_down(VK_RIGHT.0, false, true, desktop, &history);
        assert_eq!(state.editing.phase, CapturePhase::Editing);
        assert_eq!(state.selection, Some(ui_rect(-70., -30., 20., 20.)));
        let SelectionShape::Polygon(moved) = &state.shape else {
            panic!("Expected polygon")
        };
        assert_eq!(
            moved[0],
            Point {
                x: points[0].x + 10.,
                y: points[0].y
            }
        );
        state.key_down(VK_DOWN.0, true, false, desktop, &history);
        assert_eq!(state.selection, Some(ui_rect(-70., -30., 20., 21.)));
        assert!(matches!(state.shape, SelectionShape::Rectangle));
        state.editing.text = Some(ArrowCommentEditor::new(1, ArrowComment::default()));
        let previous = state.selection;
        assert_eq!(
            state.key_down(VK_LEFT.0, false, false, desktop, &history),
            None
        );
        assert_eq!(state.selection, previous);
    }

    #[test]
    fn selecting_color_copy_uses_monitor_local_pixels_and_the_selected_format() -> Result<()> {
        let bounds = ui_rect(-2., -1., 2., 1.);
        let history = SelectionHistory::default();
        let mut state = test_state(bounds);
        let image = CapturedImage {
            width: 2,
            height: 1,
            pixels: vec![0, 0, 255, 255, 0x56, 0x34, 0x12, 255],
        };
        assert_eq!(sample_color(&image, bounds, Point { x: 0., y: -1. }), None);
        state.monitors[0].1 = Arc::new(image);
        state.cursor = Point { x: -1., y: -1. };
        state.selection = Some(ui_rect(-2., -1., 1., 1.));
        assert_eq!(
            state.key_down(0x43, false, false, bounds, &history),
            Some(CaptureKey::Text(CaptureTextKind::Color)),
        );
        let mut formats = HashSet::new();
        for _ in 0..COLOR_FORMATS.len() {
            formats.insert(format_color(
                state.sampled_color().unwrap(),
                COLOR_FORMATS[state.color_format],
            ));
            assert_eq!(
                state.key_down(0x46, false, false, bounds, &history),
                Some(CaptureKey::Handled)
            );
        }
        assert_eq!(formats.len(), COLOR_FORMATS.len());
        assert_eq!(state.color_format, 0);
        assert!(formats.contains("#123456"));
        state.key_down(0x43, false, true, bounds, &history);
        assert_eq!(state.color_format, 1);
        state.finish_text(CaptureTextKind::Color)?;
        assert!(state.finished);
        assert!(matches!(&state.events[..],
            [CaptureEvent::TextCopied { text, kind: CaptureTextKind::Color }] if text == "rgb(18, 52, 86)"
        ));
        Ok(())
    }

    #[test]
    fn selecting_coordinate_copy_preserves_global_negative_coordinates() -> Result<()> {
        let bounds = ui_rect(-1920., -200., 4., 4.);
        let mut state = test_state(bounds);
        state.cursor = Point {
            x: -1919.,
            y: -199.,
        };
        assert_eq!(
            state.key_down(0x58, false, false, bounds, &SelectionHistory::default()),
            Some(CaptureKey::Text(CaptureTextKind::Coordinate)),
        );
        state.finish_text(CaptureTextKind::Coordinate)?;
        assert!(state.finished);
        assert!(matches!(&state.events[..],
            [CaptureEvent::TextCopied { text, kind: CaptureTextKind::Coordinate }] if text == "-1919, -199"
        ));
        Ok(())
    }

    fn selected_event(rect: Rect, action: CaptureAction) -> CaptureEvent {
        CaptureEvent::Selected {
            rect,
            action,
            image: CapturedImage {
                width: 1,
                height: 1,
                pixels: vec![0; 4],
            },
        }
    }

    #[test]
    fn selection_history_keeps_completed_images_and_ignores_non_image_completion() {
        let history = SelectionHistory::default();
        let first = ui_rect(-100., -50., 80., 40.);
        let second = ui_rect(10., 20., 30., 40.);
        history.remember(&selected_event(first, CaptureAction::Copy));
        for event in [
            CaptureEvent::Cancelled,
            CaptureEvent::Error("No image".into()),
            CaptureEvent::TextCopied {
                text: "#123456".into(),
                kind: CaptureTextKind::Color,
            },
            CaptureEvent::TextCopied {
                text: "1, 2".into(),
                kind: CaptureTextKind::Coordinate,
            },
            selected_event(second, CaptureAction::Longshot),
            selected_event(second, CaptureAction::Record),
        ] {
            history.remember(&event);
            assert_eq!(history.last(), Some(first));
        }
        for action in [
            CaptureAction::Confirm,
            CaptureAction::Pin,
            CaptureAction::Collage,
            CaptureAction::Save,
            CaptureAction::QuickSave,
            CaptureAction::Ocr,
            CaptureAction::QuickAsk,
        ] {
            history.remember(&selected_event(second, action));
            assert_eq!(history.last(), Some(second));
            history.remember(&selected_event(first, CaptureAction::Copy));
        }
    }

    #[test]
    fn history_shortcuts_restore_clipped_global_rectangle_into_editing() {
        let history = SelectionHistory::default();
        let desktop = ui_rect(-100., -50., 200., 100.);
        history.remember(&selected_event(
            ui_rect(-120., -60., 50., 40.),
            CaptureAction::Copy,
        ));
        for key in [0x48, VK_OEM_COMMA.0] {
            let mut state = test_state(desktop);
            state.shape = SelectionShape::Rounded { radius: 10. };
            assert_eq!(
                state.key_down(key, false, false, desktop, &history),
                Some(CaptureKey::Handled)
            );
            assert_eq!(state.selection, Some(ui_rect(-100., -50., 30., 30.)));
            assert_eq!(state.editing.phase, CapturePhase::Editing);
            assert!(matches!(state.shape, SelectionShape::Rectangle));
            assert!(state.events.is_empty());
        }
        let mut state = test_state(desktop);
        history.remember(&selected_event(
            ui_rect(200., 100., 30., 40.),
            CaptureAction::Copy,
        ));
        state.key_down(0x48, false, false, desktop, &history);
        assert_eq!(state.selection, Some(desktop));
        assert_eq!(state.editing.phase, CapturePhase::Selecting);
    }

    #[test]
    fn quick_save_shortcut_requires_editing_and_preserves_normal_save() {
        let desktop = ui_rect(-100., -50., 200., 100.);
        let history = SelectionHistory::default();
        let mut state = test_state(desktop);
        assert_eq!(state.key_down(0x53, true, true, desktop, &history), None);
        state.enter_editing(desktop);
        assert_eq!(
            state.key_down(0x53, true, true, desktop, &history),
            Some(CaptureKey::Image(CaptureAction::QuickSave))
        );
        assert_eq!(
            state.key_down(0x53, true, false, desktop, &history),
            Some(CaptureKey::Image(CaptureAction::Save))
        );
        assert_eq!(
            state.key_down(0x43, true, false, desktop, &history),
            Some(CaptureKey::Image(CaptureAction::Copy))
        );
        assert_eq!(state.key_down(0x43, false, false, desktop, &history), None);
        assert!(state.events.is_empty());
    }

    #[test]
    fn capture_tools_and_styles_require_a_matching_uncancelled_release() {
        let mut state = test_state(ui_rect(-1600., -200., 1600., 1000.));
        state.selection = Some(ui_rect(-1200., 100., 500., 200.));
        state.editing.phase = CapturePhase::Editing;
        let pen = center(state.tool_rect_for(ToolbarIcon::Pen).unwrap());
        let save = center(state.tool_rect_for(ToolbarIcon::Save).unwrap());
        assert!(state.press_control(pen));
        assert_eq!(state.editing.tool, None);
        assert!(state.events.is_empty());
        assert_eq!(state.release_control(save), (true, None));
        assert_eq!(state.editing.tool, None);
        assert!(state.press_control(pen));
        assert_eq!(state.release_control(pen), (true, None));
        assert_eq!(state.editing.tool, Some(ToolbarIcon::Pen));
        let (bar, style) = state.toolbar().unwrap();
        let fill = center(state.style_rect(style, 3));
        let color = center(state.style_rect(style, 10));
        assert!(state.press_control(fill));
        assert!(!state.editing.style.fill);
        assert_eq!(state.release_control(color), (true, None));
        assert!(!state.editing.style.fill);
        assert!(state.press_control(fill));
        assert_eq!(state.release_control(fill), (true, None));
        assert!(state.editing.style.fill);
        assert!(state.press_control(color));
        assert_eq!(state.editing.style.argb, COLORS[0]);
        assert_eq!(state.release_control(color), (true, None));
        assert_eq!(state.editing.style.argb, COLORS[1]);
        let save = center(state.tool_rect_for(ToolbarIcon::Save).unwrap());
        assert!(state.press_control(save));
        state.cancel_pointer();
        assert_eq!(state.release_control(save), (false, None));
        assert!(state.events.is_empty());
        let gap = Point {
            x: bar.x + 2.,
            y: bar.y + 2.,
        };
        assert!(state.press_control(gap));
        assert_eq!(state.release_control(save), (true, None));
        assert_eq!(state.release_control(save), (false, None));
        assert!(state.editing.points.is_empty());
        assert!(state.editing.drag.is_none());
    }

    #[test]
    fn save_mouse_release_hides_overlay_and_emits_deferred_save() -> Result<()> {
        let _desktop = crate::pin_window::NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let monitor = monitors()?.remove(0);
        let rect = ui_rect(monitor.bounds.x, monitor.bounds.y, 12., 12.);
        let mut state = test_state(rect);
        state.monitors[0].0 = monitor;
        state.editing.phase = CapturePhase::Editing;
        let state = Rc::new(RefCell::new(state));
        let window = unsafe {
            let instance = GetModuleHandleW(None)?;
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(overlay_proc),
                hInstance: instance.into(),
                lpszClassName: w!("OrbmentCaptureSaveReleaseTest"),
                ..Default::default()
            });
            TestWindow(CreateWindowExW(
                WS_EX_TOOLWINDOW,
                w!("OrbmentCaptureSaveReleaseTest"),
                w!("Save release"),
                WS_POPUP,
                rect.x as i32,
                rect.y as i32,
                1,
                1,
                None,
                None,
                Some(instance.into()),
                None,
            )?)
        };
        let surface = Box::new(OverlaySurface {
            state: state.clone(),
            monitor: 0,
            target: RefCell::new(PresentTarget::new(
                Rc::new(D2dContext::new()?),
                window.0,
                1,
                1,
            )?),
            masked: RefCell::new(None),
            scratch: RefCell::new(None),
            backdrop: RefCell::new(None),
        });
        let hwnd = window.0;
        state.borrow_mut().windows.push(hwnd.0 as isize);
        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, &*surface as *const _ as isize);
        }
        let mut capture = CaptureAndPinWindows {
            windows: vec![(hwnd, surface)],
            state: state.clone(),
        };
        std::mem::forget(window);
        let save = {
            let state = state.borrow();
            center(state.tool_rect_for(ToolbarIcon::Save).unwrap())
        };
        let mut client = POINT {
            x: save.x.round() as i32,
            y: save.y.round() as i32,
        };
        ensure!(
            unsafe { ScreenToClient(hwnd, &mut client) }.as_bool(),
            "Cannot locate test Save button"
        );
        let pointer = pointer_lparam(Point {
            x: f64::from(client.x),
            y: f64::from(client.y),
        });
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }
        for message in [WM_CANCELMODE, WM_CAPTURECHANGED] {
            unsafe {
                SendMessageW(hwnd, WM_LBUTTONDOWN, Some(WPARAM(0)), Some(pointer));
                SendMessageW(hwnd, message, None, None);
                SendMessageW(hwnd, WM_LBUTTONUP, Some(WPARAM(0)), Some(pointer));
            }
            assert!(capture.poll().is_empty());
            assert!(!capture.finished());
            assert!(state.borrow().editing.pressed_tool.is_none());
        }
        unsafe {
            SendMessageW(hwnd, WM_LBUTTONDOWN, Some(WPARAM(0)), Some(pointer));
        }
        assert!(capture.poll().is_empty());
        assert!(!capture.finished());
        assert_eq!(state.borrow().editing.pressed_tool, Some(ToolbarIcon::Save));
        assert!(unsafe { IsWindowVisible(hwnd).as_bool() });
        unsafe {
            SendMessageW(hwnd, WM_LBUTTONUP, Some(WPARAM(0)), Some(pointer));
        }
        assert!(capture.finished());
        assert!(!unsafe { IsWindowVisible(hwnd).as_bool() });
        assert_ne!(unsafe { GetCapture() }, hwnd);
        assert!(matches!(
            capture.poll().as_slice(),
            [CaptureEvent::Selected { image, rect: selected, action: CaptureAction::Save }]
                if *selected == rect && image.width == 12 && image.height == 12
        ));
        unsafe {
            SendMessageW(hwnd, WM_LBUTTONUP, Some(WPARAM(0)), Some(pointer));
            assert_eq!(SendMessageW(hwnd, WM_GETTEXTLENGTH, None, None).0, 12);
            SetWindowPos(
                hwnd,
                None,
                0,
                0,
                3,
                4,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
        }
        assert!(capture.poll().is_empty());
        drop(capture);
        assert!(!unsafe { IsWindow(Some(hwnd)).as_bool() });
        Ok(())
    }

    fn test_recording_state(work: Rect, scale: f64) -> RecordingHudState {
        RecordingHudState {
            region: ui_rect(work.x + 60., work.y + 100., 640., 480.),
            work,
            scale,
            frame: HWND::default(),
            toolbar: HWND::default(),
            system_audio: true,
            microphone: false,
            encode_format: 0,
            active: false,
            pending: false,
            closed: false,
            started: None,
            pause_started: None,
            paused_elapsed: Duration::ZERO,
            position: None,
            drag: None,
            pressed: None,
            hovered: None,
            card: Rect::default(),
            buttons: Vec::new(),
            events: Vec::new(),
            wake: None,
        }
    }

    #[test]
    fn recording_layout_keeps_tooltips_and_hit_targets_inside_its_window() -> Result<()> {
        let work = ui_rect(-1920., -200., 1920., 1080.);
        for scale in [1., 1.25, 2.] {
            for active in [false, true] {
                for y in [work.y, work.y + work.height] {
                    let mut state = test_recording_state(work, scale);
                    state.active = active;
                    state.position = Some(Point { x: work.x, y });
                    let (_, bounds) = state.toolbar_canvas()?;
                    assert_eq!(state.card.height, 52. * scale);
                    assert_eq!(state.buttons.len(), if active { 3 } else { 5 });
                    let buttons = state.buttons.clone();
                    for (button, control) in buttons {
                        assert_eq!(button.height, 40. * scale);
                        assert_eq!(
                            button.width,
                            if control == RecordingControl::Format {
                                56. * scale
                            } else {
                                40. * scale
                            }
                        );
                        assert_eq!(state.control_at(center(button)), Some(control));
                        assert_eq!(state.card.intersection(button), Some(button));
                        state.hovered = Some(control);
                        let (_, hovered_bounds) = state.toolbar_canvas()?;
                        assert_eq!(hovered_bounds, bounds);
                        assert_eq!(state.control_at(center(button)), Some(control));
                        let text = render_ui_text(
                            &state.control_title(control),
                            16. * scale,
                            true,
                            0xffffffff,
                        )?;
                        let card = ui_rect(
                            state.card.x + bounds.x,
                            state.card.y + bounds.y,
                            state.card.width,
                            state.card.height,
                        );
                        let button = ui_rect(
                            button.x + bounds.x,
                            button.y + bounds.y,
                            button.width,
                            button.height,
                        );
                        let tooltip = recording_tooltip_bounds(&text, button, card, scale, work);
                        assert_eq!(bounds.intersection(tooltip), Some(tooltip));
                        assert_eq!(work.intersection(tooltip), Some(tooltip));
                        assert!(card.intersection(tooltip).is_none());
                        assert_eq!(
                            state.control_at(Point {
                                x: center(tooltip).x - bounds.x,
                                y: center(tooltip).y - bounds.y,
                            }),
                            None
                        );
                    }
                }
            }
        }
        Ok(())
    }

    #[test]
    fn recording_buttons_require_matching_release_and_obey_pending_state() -> Result<()> {
        let mut state = test_recording_state(ui_rect(0., 0., 1920., 1080.), 1.25);
        state.toolbar_canvas()?;
        let point = |state: &RecordingHudState, control| {
            center(state.buttons.iter().find(|(_, c)| *c == control).unwrap().0)
        };
        let begin = point(&state, RecordingControl::Begin);
        let cancel = point(&state, RecordingControl::Cancel);
        state.press_control(begin);
        assert!(!state.pending);
        assert!(state.events.is_empty());
        assert_eq!(state.release_control(cancel), None);
        state.press_control(begin);
        assert_eq!(state.release_control(begin), Some(RecordingControl::Begin));
        assert_eq!(state.release_control(begin), None);
        state.press_control(begin);
        state.cancel_pointer();
        assert_eq!(state.release_control(begin), None);
        state.pending = true;
        state.press_control(begin);
        assert_eq!(state.release_control(begin), None);
        state.press_control(cancel);
        assert_eq!(
            state.release_control(cancel),
            Some(RecordingControl::Cancel)
        );
        state.closed = true;
        state.press_control(cancel);
        assert_eq!(state.release_control(cancel), None);
        Ok(())
    }

    #[test]
    fn switching_windows_highlights_only_the_new_window_until_probe_completion() {
        let desktop = ui_rect(0., 0., 800., 600.);
        let first = ui_rect(0., 0., 400., 600.);
        let second = ui_rect(400., 0., 400., 600.);
        let mut state = test_state(desktop);
        state.smart = true;
        state.snapshots = vec![
            WindowSnapshot {
                hwnd: 7,
                bounds: first,
            },
            WindowSnapshot {
                hwnd: 8,
                bounds: second,
            },
        ];
        state.editing.probe_window = Some(7);
        state.cursor = Point { x: 50., y: 50. };
        state.editing.probe_point = Some(state.cursor);
        state.set_hierarchy(vec![ui_rect(20., 20., 100., 100.)]);
        state.cursor = Point { x: 450., y: 50. };
        assert!(state.smart_hover(HWND::default()));
        assert_eq!(state.hierarchy, vec![second]);
        assert_eq!(state.selection, Some(second));
        assert_eq!(state.editing.probe_window, Some(8));
        let request = state.probe.request.0.lock().unwrap();
        assert_eq!(request.as_ref().unwrap().hwnd, 8);
    }

    #[test]
    fn hover_preserves_resolved_selection_until_current_probe_arrives() {
        let bounds = ui_rect(-200., -100., 400., 300.);
        let mut state = test_state(bounds);
        state.smart = true;
        state.selection = None;
        state.snapshots = vec![WindowSnapshot { hwnd: 7, bounds }];
        state.cursor = Point { x: -180., y: -80. };
        assert!(state.smart_hover(HWND::default()));
        assert_eq!(state.selection, Some(bounds));
        let first = ui_rect(-190., -90., 80., 30.);
        assert!(state.apply_probe_result(ProbeResult {
            hwnd: 7,
            point: state.cursor,
            generation: state.generation,
            valid: true,
            rectangles: vec![first],
            default_level: 0,
            tree: None,
        }));
        let previous_point = state.cursor;
        state.cursor.x += 10.;
        // Mouse movement may precede the timer that assigns a new generation.
        assert!(!state.apply_probe_result(ProbeResult {
            hwnd: 7,
            point: previous_point,
            generation: state.generation,
            valid: true,
            rectangles: vec![bounds],
            default_level: 0,
            tree: None,
        }));
        assert!(!state.smart_hover(HWND::default()));
        assert_eq!(state.selection, Some(first));
        let current = ui_rect(-200., -100., 200., 80.);
        assert!(state.apply_probe_result(ProbeResult {
            hwnd: 7,
            point: state.cursor,
            generation: state.generation,
            valid: true,
            rectangles: vec![current],
            default_level: 0,
            tree: None,
        }));
        assert_eq!(state.selection, Some(current));
        assert!(!state.hierarchy.contains(&first));
        assert!(!state.apply_probe_result(ProbeResult {
            hwnd: 7,
            point: state.cursor,
            generation: state.generation,
            valid: true,
            rectangles: vec![current],
            default_level: 0,
            tree: None,
        }));
        assert!(!state.apply_probe_result(ProbeResult {
            hwnd: 7,
            point: state.cursor,
            generation: state.generation - 1,
            valid: true,
            rectangles: vec![first],
            default_level: 0,
            tree: None,
        }));
        assert_eq!(state.selection, Some(current));
    }

    #[test]
    fn smart_fast_click_between_same_window_messages_uses_cache_without_submitting_old_box() {
        let desktop = ui_rect(-1920., -200., 1920., 1080.);
        let window = ui_rect(-1600., -100., 900., 700.);
        let list = ui_rect(-1560., -40., 560., 600.);
        let sidebar = ui_rect(-980., -40., 260., 600.);
        let msg_a = ui_rect(-1540., -20., 500., 90.);
        let text_a = ui_rect(-1460., 0., 260., 36.);
        let msg_b = ui_rect(-1540., 90., 500., 90.);

        // Same-window cache has msg_a expanded and sibling msg_b unexpanded (children = None).
        let mut cached = test_typed_tree(&[
            (window, None, NodeKind::Other),
            (list, Some(0), NodeKind::Other),
            (sidebar, Some(0), NodeKind::Structural),
            (msg_a, Some(1), NodeKind::ListItem),
            (msg_b, Some(1), NodeKind::ListItem),
            (text_a, Some(3), NodeKind::TextFragment),
        ]);
        cached.nodes[2].children = None;
        cached.nodes[4].children = None;

        let mut state = test_state(desktop);
        state.smart = true;
        state.selection = None;
        state.snapshots = vec![WindowSnapshot {
            hwnd: 7,
            bounds: window,
        }];
        let point_a = center(text_a);
        state.cursor = point_a;
        assert!(state.smart_hover(HWND::default()));
        assert!(state.apply_probe_result(ProbeResult {
            hwnd: 7,
            point: point_a,
            generation: state.generation,
            valid: true,
            rectangles: vec![text_a, msg_a, list, window],
            default_level: 1,
            tree: Some(Arc::new(cached)),
        }));
        assert_eq!(state.selection, Some(msg_a));

        // Rapid jump from A to sibling message B hits the same-window cache immediately.
        let point_b = center(msg_b);
        state.begin_selection_press(HWND::default(), point_b);
        assert_eq!(state.selection, Some(msg_b));
        assert_eq!(state.release_selection(desktop), None);
        assert_eq!(state.editing.phase, CapturePhase::Editing);
        assert_eq!(state.selection, Some(msg_b));

        // Jumping to an unexpanded non-ListItem pane must never keep A or expand to full window.
        state.editing = CaptureEditor::default();
        state.selection = Some(msg_a);
        state.editing.probe_window = Some(7);
        state.editing.probe_point = Some(point_a);
        state.editing.smart_resolved = true;
        let item_s = ui_rect(-960., 20., 220., 48.);
        let point_s = center(item_s);
        state.begin_selection_press(HWND::default(), point_s);
        assert_eq!(state.selection, None);
        // Probe arriving while the button is still held (before drag) updates selection cleanly.
        assert!(state.apply_probe_result(ProbeResult {
            hwnd: 7,
            point: point_s,
            generation: state.generation,
            valid: true,
            rectangles: vec![item_s, sidebar, window],
            default_level: 0,
            tree: None,
        }));
        assert_eq!(state.selection, Some(item_s));
        assert_eq!(state.release_selection(desktop), None);
        assert_eq!(state.editing.phase, CapturePhase::Editing);
        assert_eq!(state.selection, Some(item_s));
    }

    #[test]
    fn smart_unknown_region_click_waits_for_matching_probe_and_ignores_stale_or_expired() {
        let desktop = ui_rect(0., 0., 1000., 700.);
        let window = ui_rect(50., 50., 800., 600.);
        let msg_a = ui_rect(100., 100., 360., 70.);
        let msg_b = ui_rect(100., 260., 360., 70.);
        let text_b = ui_rect(150., 280., 200., 24.);
        let mut state = test_state(desktop);
        state.smart = true;
        state.selection = None;
        state.snapshots = vec![WindowSnapshot {
            hwnd: 7,
            bounds: window,
        }];
        let point_a = center(msg_a);
        state.cursor = point_a;
        assert!(state.smart_hover(HWND::default()));
        let gen_a = state.generation;
        assert!(state.apply_probe_result(ProbeResult {
            hwnd: 7,
            point: point_a,
            generation: gen_a,
            valid: true,
            rectangles: vec![msg_a, window],
            default_level: 0,
            tree: None,
        }));
        assert_eq!(state.selection, Some(msg_a));

        // Fast press+release on unknown point B must not submit old box A or full window.
        let point_b = center(text_b);
        let t0 = Instant::now();
        state.begin_selection_press(HWND::default(), point_b);
        assert_eq!(state.selection, None);
        assert_eq!(state.release_selection_at(desktop, t0), None);
        assert_eq!(state.editing.phase, CapturePhase::Selecting);
        assert!(state.editing.pending_click.is_some());

        // Stale reply for A or wrong generation cannot alter selection or confirm.
        assert_eq!(
            state.handle_probe_result(
                ProbeResult {
                    hwnd: 7,
                    point: point_a,
                    generation: gen_a,
                    valid: true,
                    rectangles: vec![msg_a, window],
                    default_level: 0,
                    tree: None,
                },
                desktop,
            ),
            (false, None),
        );
        assert_eq!(
            state.handle_probe_result(
                ProbeResult {
                    hwnd: 7,
                    point: point_b,
                    generation: state.generation - 1,
                    valid: true,
                    rectangles: vec![window],
                    default_level: 0,
                    tree: None,
                },
                desktop,
            ),
            (false, None),
        );
        assert_eq!(state.editing.phase, CapturePhase::Selecting);
        assert_eq!(state.selection, None);

        // Matching reply confirms the pending click (and preserves longshot_on_release).
        state.longshot_on_release = true;
        assert_eq!(
            state.handle_probe_result(
                ProbeResult {
                    hwnd: 7,
                    point: point_b,
                    generation: state.generation,
                    valid: true,
                    rectangles: vec![text_b, msg_b, window],
                    default_level: 1,
                    tree: None,
                },
                desktop,
            ),
            (true, Some(CaptureAction::Longshot)),
        );
        assert_eq!(state.editing.phase, CapturePhase::Editing);
        assert_eq!(state.selection, Some(msg_b));
        assert!(state.editing.pending_click.is_none());

        // Timeout clears pending click without submitting stale box or expanding to window.
        let mut timed = test_state(desktop);
        timed.smart = true;
        timed.selection = None;
        timed.snapshots = vec![WindowSnapshot {
            hwnd: 7,
            bounds: window,
        }];
        timed.cursor = point_a;
        timed.smart_hover(HWND::default());
        timed.apply_probe_result(ProbeResult {
            hwnd: 7,
            point: point_a,
            generation: timed.generation,
            valid: true,
            rectangles: vec![msg_a, window],
            default_level: 0,
            tree: None,
        });
        timed.begin_selection_press(HWND::default(), point_b);
        assert_eq!(timed.release_selection_at(desktop, t0), None);
        assert!(!timed.expire_pending_click(t0 + Duration::from_millis(100)));
        assert!(timed.expire_pending_click(t0 + SMART_CLICK_WAIT));
        assert!(timed.editing.pending_click.is_none());
        assert_eq!(timed.editing.phase, CapturePhase::Selecting);
        assert_eq!(timed.selection, None);
    }

    #[test]
    fn smart_manual_drag_from_unknown_area_ignores_inflight_probe_and_commits_drag() {
        let desktop = ui_rect(0., 0., 1000., 700.);
        let window = ui_rect(50., 50., 800., 600.);
        let msg_a = ui_rect(100., 100., 300., 60.);
        let mut state = test_state(desktop);
        state.smart = true;
        state.selection = None;
        state.snapshots = vec![WindowSnapshot {
            hwnd: 7,
            bounds: window,
        }];
        let point_a = center(msg_a);
        state.cursor = point_a;
        state.smart_hover(HWND::default());
        state.apply_probe_result(ProbeResult {
            hwnd: 7,
            point: point_a,
            generation: state.generation,
            valid: true,
            rectangles: vec![msg_a, window],
            default_level: 0,
            tree: None,
        });

        let drag_start = Point { x: 520., y: 240. };
        let drag_end = Point { x: 740., y: 410. };
        state.begin_selection_press(HWND::default(), drag_start);
        assert_eq!(state.selection, None);
        let inflight_gen = state.generation;
        state.cursor = drag_end;
        state.begin_manual_drag(drag_start, drag_end);
        let dragged = Rect::from_points(drag_start, drag_end);
        assert_eq!(state.selection, Some(dragged));

        // Arriving probe for drag_start must not overwrite the manual drag box.
        assert!(!state.apply_probe_result(ProbeResult {
            hwnd: 7,
            point: drag_start,
            generation: inflight_gen,
            valid: true,
            rectangles: vec![ui_rect(500., 220., 120., 40.), window],
            default_level: 0,
            tree: None,
        }));
        assert_eq!(state.selection, Some(dragged));
        assert_eq!(state.release_selection(desktop), None);
        assert_eq!(state.editing.phase, CapturePhase::Editing);
        assert_eq!(state.selection, Some(dragged));
    }

    #[test]
    fn smart_manual_lock_preserves_wheel_and_tab_on_small_move_and_releases_on_exit_or_window_switch()
     {
        let desktop = ui_rect(0., 0., 1200., 700.);
        let win_a = ui_rect(0., 0., 600., 700.);
        let win_b = ui_rect(500., 0., 700., 700.);
        let list = ui_rect(40., 40., 440., 560.);
        let msg = ui_rect(60., 80., 380., 90.);
        let text = ui_rect(120., 100., 200., 30.);
        let history = SelectionHistory::default();

        let mut state = test_state(desktop);
        state.smart = true;
        state.selection = None;
        // Put win_b first so overlapping strip [500..600] belongs to win_b (topmost).
        state.snapshots = vec![
            WindowSnapshot {
                hwnd: 8,
                bounds: win_b,
            },
            WindowSnapshot {
                hwnd: 7,
                bounds: win_a,
            },
        ];
        let start = center(text);
        state.cursor = start;
        state.smart_hover(HWND::default());
        assert!(state.apply_probe_result(ProbeResult {
            hwnd: 7,
            point: start,
            generation: state.generation,
            valid: true,
            rectangles: vec![text, msg, list, win_a],
            default_level: 1,
            tree: None,
        }));
        assert_eq!(state.selection, Some(msg));

        // Wheel up to parent list: moving 1px inside list must stay on list.
        assert!(state.step_hierarchy(false));
        assert_eq!(state.selection, Some(list));
        state.cursor = Point {
            x: start.x + 1.,
            y: start.y,
        };
        assert!(!state.smart_hover(HWND::default()));
        assert_eq!(state.selection, Some(list));
        assert!(!state.apply_probe_result(ProbeResult {
            hwnd: 7,
            point: state.cursor,
            generation: state.generation,
            valid: true,
            rectangles: vec![text, msg, list, win_a],
            default_level: 1,
            tree: None,
        }));

        // Wheel down twice reaches text fragment; 1px move inside text stays on text.
        assert!(state.step_hierarchy(true));
        assert_eq!(state.selection, Some(msg));
        assert!(state.step_hierarchy(true));
        assert_eq!(state.selection, Some(text));
        state.cursor = Point {
            x: start.x + 2.,
            y: start.y,
        };
        assert!(!state.smart_hover(HWND::default()));
        assert_eq!(state.selection, Some(text));

        // Moving outside locked text releases lock.
        state.cursor = Point { x: 70., y: 200. };
        assert!(state.smart_hover(HWND::default()));
        assert!(state.editing.manual_lock.is_none());
        assert_eq!(state.selection, None);

        // Tab selects whole window and holds on 1px move; second Tab returns to message.
        state.cursor = start;
        state.smart_hover(HWND::default());
        state.apply_probe_result(ProbeResult {
            hwnd: 7,
            point: start,
            generation: state.generation,
            valid: true,
            rectangles: vec![text, msg, list, win_a],
            default_level: 1,
            tree: None,
        });
        assert_eq!(
            state.key_down(VK_TAB.0, false, false, desktop, &history),
            Some(CaptureKey::Handled),
        );
        assert_eq!(state.selection, Some(win_a));
        state.cursor = Point {
            x: start.x + 1.,
            y: start.y + 1.,
        };
        assert!(!state.smart_hover(HWND::default()));
        assert_eq!(state.selection, Some(win_a));
        assert_eq!(
            state.key_down(VK_TAB.0, false, false, desktop, &history),
            Some(CaptureKey::Handled),
        );
        assert_eq!(state.selection, Some(msg));
        assert!(state.editing.manual_lock.is_none());

        // Tab to whole window again, then move into overlapping window 8 -> lock releases.
        state.key_down(VK_TAB.0, false, false, desktop, &history);
        assert_eq!(state.selection, Some(win_a));
        state.cursor = Point { x: 550., y: 120. };
        assert!(state.smart_hover(HWND::default()));
        assert!(state.editing.manual_lock.is_none());
        assert_eq!(state.editing.probe_window, Some(8));
        assert_eq!(state.selection, Some(win_b));
    }

    #[test]
    fn smart_default_hit_prefers_reliable_list_item_while_keeping_children_for_wheel() {
        let window = ui_rect(0., 0., 800., 600.);
        let list = ui_rect(20., 20., 460., 560.);
        let msg = ui_rect(30., 30., 420., 100.);
        let bubble = ui_rect(90., 40., 280., 64.);
        let text = ui_rect(104., 52., 240., 24.);
        let avatar = ui_rect(38., 40., 40., 40.);
        let action_btn = ui_rect(384., 44., 28., 28.);

        let photo_msg = ui_rect(30., 150., 420., 220.);
        let big_photo = ui_rect(90., 164., 260., 180.);

        let plain_pane = ui_rect(500., 20., 280., 300.);
        let plain_text = ui_rect(520., 60., 200., 24.);

        let tree = test_typed_tree(&[
            (window, None, NodeKind::Other),
            (list, Some(0), NodeKind::Other),
            (msg, Some(1), NodeKind::ListItem),
            (bubble, Some(2), NodeKind::Structural),
            (text, Some(3), NodeKind::TextFragment),
            (avatar, Some(2), NodeKind::MediaOrButton),
            (action_btn, Some(2), NodeKind::MediaOrButton),
            (photo_msg, Some(1), NodeKind::ListItem),
            (big_photo, Some(7), NodeKind::MediaOrButton),
            (plain_pane, Some(0), NodeKind::Structural),
            (plain_text, Some(9), NodeKind::TextFragment),
        ]);

        // Text fragment, bubble, avatar, and small button all default to the full message,
        // while keeping the child at index 0 so wheel can step back to it.
        for (point, child_rect) in [
            (center(text), text),
            (center(avatar), avatar),
            (center(action_btn), action_btn),
        ] {
            let hit = tree.query_cached(point);
            assert!(hit.complete);
            assert_eq!(hit.rectangles[0], child_rect);
            assert_eq!(hit.rectangles[hit.default_level], msg);
        }

        // Large standalone media image inside a ListItem stays directly targeted.
        let photo_hit = tree.query_cached(center(big_photo));
        assert_eq!(photo_hit.default_level, 0);
        assert_eq!(photo_hit.rectangles[0], big_photo);
        assert_eq!(photo_hit.rectangles[1], photo_msg);

        // Plain structural container without a ListItem keeps original deepest hit.
        let plain_hit = tree.query_cached(center(plain_text));
        assert_eq!(plain_hit.default_level, 0);
        assert_eq!(plain_hit.rectangles[0], plain_text);

        // Near-fullscreen unreliable ListItem never promotes over its child text.
        let huge_item = ui_rect(4., 4., 792., 592.);
        let inner_text = ui_rect(60., 60., 180., 24.);
        let unreliable = test_typed_tree(&[
            (window, None, NodeKind::Other),
            (huge_item, Some(0), NodeKind::ListItem),
            (inner_text, Some(1), NodeKind::TextFragment),
        ]);
        let unreliable_hit = unreliable.query_cached(center(inner_text));
        assert_eq!(unreliable_hit.default_level, 0);
        assert_eq!(unreliable_hit.rectangles[0], inner_text);
    }

    #[test]
    fn pin_hotkey_finishes_an_in_progress_drag_without_mouse_release() -> Result<()> {
        let desktop = virtual_desktop();
        let bounds = ui_rect(desktop.x, desktop.y, 12., 12.);
        let mut state = test_state(bounds);
        state.selection = None;
        state.origin = Some(Point {
            x: bounds.x + 2.,
            y: bounds.y + 3.,
        });
        state.cursor = Point {
            x: bounds.x + 9.,
            y: bounds.y + 10.,
        };
        let expected = state.shape.constrain(state.origin.unwrap(), state.cursor);
        let mut capture = CaptureAndPinWindows {
            windows: Vec::new(),
            state: Rc::new(RefCell::new(state)),
        };
        assert!(capture.finish_as_pin()?);
        assert!(matches!(capture.poll().as_slice(),
            [CaptureEvent::Selected { image, rect, action: CaptureAction::Pin }]
                if *rect == expected && image.width == 7 && image.height == 7
        ));
        assert!(capture.finished());
        Ok(())
    }

    #[test]
    fn local_controls_use_only_their_clipped_bounds_on_large_negative_monitors() {
        let monitor = ui_rect(-3840., -200., 3840., 2160.);
        let parts = [
            ui_rect(-1000., 1500., 760., 65.),
            ui_rect(-1000., 1572., 705., 58.),
            ui_rect(-700., 1435., 220., 50.),
        ];
        let bounds = local_canvas_bounds(&parts, monitor, 8.).unwrap();
        assert_eq!(bounds, ui_rect(-1008., 1427., 776., 211.));
        assert!(bounds.width * bounds.height < monitor.width * monitor.height / 40.);
        assert_eq!(
            local_canvas_bounds(&[ui_rect(-3850., -210., 30., 30.)], monitor, 2.),
            Some(ui_rect(-3840., -200., 22., 22.)),
        );
        assert!(local_canvas_bounds(&[ui_rect(10., 10., 10., 10.)], monitor, 2.).is_none());
    }

    #[test]
    fn repaint_reuses_pixel_storage_and_erases_previous_local_controls() {
        let background = CapturedImage {
            width: 12,
            height: 8,
            pixels: vec![17; 12 * 8 * 4],
        };
        let mut scratch = None;
        let frame = prepare_frame(&mut scratch, &background);
        let allocation = frame.pixels.as_ptr();
        fill_ui_rect(frame, ui_rect(-2., 1., 5., 2.), 0xff1677ff);
        assert_eq!(&frame.pixels[12 * 4..][..4], &[255, 119, 22, 255]);
        assert_eq!(&frame.pixels[15 * 4..][..4], &[17; 4]);
        let frame = prepare_frame(&mut scratch, &background);
        assert_eq!(frame.pixels.as_ptr(), allocation);
        assert_eq!(frame.pixels, background.pixels);
    }

    #[test]
    fn completing_capture_defers_synchronous_hide_until_state_is_released() -> Result<()> {
        let _desktop = crate::pin_window::NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let desktop = virtual_desktop();
        let rect = Rect {
            x: desktop.x,
            y: desktop.y,
            width: 2.0,
            height: 2.0,
        };
        let pixels = vec![17; 16];
        let state = Rc::new(RefCell::new(test_state(rect)));
        let window = unsafe {
            let instance = GetModuleHandleW(None)?;
            RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(test_window_proc),
                hInstance: instance.into(),
                lpszClassName: w!("OrbmentCaptureReentrancyTest"),
                ..Default::default()
            });
            TestWindow(CreateWindowExW(
                WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                w!("OrbmentCaptureReentrancyTest"),
                w!("Orbment capture test"),
                WS_POPUP,
                desktop.x as i32 - 10,
                desktop.y as i32 - 10,
                1,
                1,
                None,
                None,
                Some(instance.into()),
                None,
            )?)
        };
        state.borrow_mut().windows.push(window.0.0 as isize);
        unsafe {
            SetWindowLongPtrW(window.0, GWLP_USERDATA, Rc::as_ptr(&state) as isize);
            let _ = ShowWindow(window.0, SW_SHOWNOACTIVATE);
        }
        HIDE_BORROWABLE.set(None);
        let mut borrowed = state.borrow_mut();
        borrowed.enter_editing(desktop);
        assert_eq!(borrowed.editing.phase, CapturePhase::Editing);
        assert!(!borrowed.finished);
        assert!(borrowed.events.is_empty());
        let windows = borrowed.finish(CaptureAction::Copy)?;
        assert!(borrowed.finished);
        assert!(matches!(
            borrowed.events.as_slice(),
            [CaptureEvent::Selected { image, .. }] if image.pixels == pixels
        ));
        assert!(unsafe { IsWindowVisible(window.0).as_bool() });
        assert_eq!(HIDE_BORROWABLE.get(), None);
        let wake = borrowed.wake;
        drop(borrowed);
        hide_capture_windows(&windows, wake);
        assert_eq!(HIDE_BORROWABLE.get(), Some(true));
        assert!(!unsafe { IsWindowVisible(window.0).as_bool() });
        {
            let mut state = state.borrow_mut();
            state.finished = false;
            state.events.clear();
        }
        unsafe {
            let _ = ShowWindow(window.0, SW_SHOWNOACTIVATE);
        }
        let mut capture = CaptureAndPinWindows {
            windows: Vec::new(),
            state: state.clone(),
        };
        HIDE_BORROWABLE.set(None);
        assert!(capture.finish_as_pin()?);
        assert_eq!(HIDE_BORROWABLE.get(), Some(true));
        assert!(matches!(
            capture.poll().as_slice(),
            [CaptureEvent::Selected {
                action: CaptureAction::Pin,
                ..
            }]
        ));
        assert!(!capture.finish_as_pin()?);
        Ok(())
    }

    #[test]
    fn resize_handles_support_negative_desktop_coordinates_and_minimum_size() {
        let desktop = ui_rect(-1920., -200., 3840., 1280.);
        let rect = ui_rect(-300., -100., 200., 150.);
        assert_eq!(
            resized_selection(rect, 0, Point { x: -500., y: -180. }, desktop),
            ui_rect(-500., -180., 400., 230.)
        );
        assert_eq!(
            resized_selection_with_handle(rect, 3, Point { x: -400., y: 100. }, desktop),
            (ui_rect(-400., -100., 100., 150.), 7)
        );
        assert_eq!(
            resized_selection_with_handle(rect, 3, Point { x: -300.5, y: 100. }, desktop),
            (ui_rect(-301., -100., 1., 150.), 7)
        );
        assert_eq!(
            resized_selection_with_handle(rect, 3, Point { x: -300., y: 100. }, desktop),
            (ui_rect(-300., -100., 1., 150.), 3)
        );
        assert_eq!(
            resized_selection_with_handle(rect, 3, Point { x: -299.5, y: 100. }, desktop),
            (ui_rect(-300., -100., 1., 150.), 3)
        );
        let clipped = resized_selection(rect, 4, Point { x: 9000., y: 9000. }, desktop);
        assert_eq!(clipped.x + clipped.width, 1920.);
        assert_eq!(clipped.y + clipped.height, 1080.);
    }

    #[test]
    fn selection_and_mark_handles_flip_repeatedly_update_cursors_and_cancel_cleanly() {
        let desktop = ui_rect(-200., -100., 600., 500.);
        let initial = ui_rect(0., 50., 120., 80.); // x: [0, 120], y: [50, 130]
        let mut state = test_state(desktop);
        state.selection = Some(initial);
        state.enter_editing(desktop);

        // Selection handle 6 (bottom-left) keeps top-right (120, 50) fixed across quadrants.
        state.editing.drag = Some(SelectionDrag::Resize {
            handle: 6,
            active_handle: 6,
            rect: initial,
        });
        for (target, expected_rect, expected_cursor) in [
            (
                Point { x: 180., y: 110. },
                ui_rect(120., 50., 60., 60.),
                IDC_SIZENWSE,
            ),
            (
                Point { x: 180., y: 10. },
                ui_rect(120., 10., 60., 40.),
                IDC_SIZENESW,
            ),
            (
                Point { x: 40., y: 10. },
                ui_rect(40., 10., 80., 40.),
                IDC_SIZENWSE,
            ),
            (
                Point { x: 120.4, y: 50.4 },
                ui_rect(120., 50., 1., 1.),
                IDC_SIZENWSE,
            ),
            (
                Point { x: 119.6, y: 49.6 },
                ui_rect(119., 49., 1., 1.),
                IDC_SIZENWSE,
            ),
            (
                Point { x: 120., y: 50. },
                ui_rect(119., 50., 1., 1.),
                IDC_SIZENESW,
            ),
            (Point { x: 0., y: 130. }, initial, IDC_SIZENESW),
            (
                Point { x: 160., y: 20. },
                ui_rect(120., 20., 40., 30.),
                IDC_SIZENESW,
            ),
        ] {
            state.drag_selection(target, desktop);
            assert_eq!(state.selection, Some(expected_rect));
            assert_eq!(state.cursor_for(target), expected_cursor);
        }
        // Cancelling restores the original selection rectangle.
        state.cancel_pointer();
        assert!(state.editing.drag.is_none());
        assert_eq!(state.selection, Some(initial));

        // All 8 selection handles flip repeatedly with edge handles changing only one axis.
        for handle in 0..8 {
            state.editing.drag = Some(SelectionDrag::Resize {
                handle,
                active_handle: handle,
                rect: initial,
            });
            let (anchor_x, anchor_y) = (
                if matches!(handle, 0 | 6 | 7) {
                    Some(120.)
                } else if matches!(handle, 2..=4) {
                    Some(0.)
                } else {
                    None
                },
                if matches!(handle, 0..=2) {
                    Some(130.)
                } else if matches!(handle, 4..=6) {
                    Some(50.)
                } else {
                    None
                },
            );
            for (dx, dy) in [
                (-50., -40.),
                (-0.4, -0.4),
                (0., 0.),
                (0.4, 0.4),
                (50., 40.),
                (-30., 30.),
            ] {
                let pt = Point {
                    x: anchor_x.map_or(dx * 5., |ax| ax + dx),
                    y: anchor_y.map_or(dy * 5., |ay| ay + dy),
                };
                state.drag_selection(pt, desktop);
                let r = state.selection.unwrap();
                assert!(r.width >= 1. && r.height >= 1.);
                if let Some(ax) = anchor_x {
                    assert!(r.x == ax || r.x + r.width == ax);
                } else {
                    assert_eq!((r.x, r.width), (0., 120.));
                    assert_eq!(state.cursor_for(pt), IDC_SIZENS);
                }
                if let Some(ay) = anchor_y {
                    assert!(r.y == ay || r.y + r.height == ay);
                } else {
                    assert_eq!((r.y, r.height), (50., 80.));
                    assert_eq!(state.cursor_for(pt), IDC_SIZEWE);
                }
            }
            state.cancel_pointer();
            assert_eq!(state.selection, Some(initial));
        }

        // Area marks in capture overlay flip across handles with cursor updates, 1 undo, and cancel restore.
        let mark_bounds = ui_rect(20., 15., 40., 30.); // local x: [20, 60], y: [15, 45]
        for kind in [
            MarkKind::Rectangle {
                bounds: mark_bounds,
            },
            MarkKind::RoundedRectangle {
                bounds: mark_bounds,
                radius: 8.,
            },
            MarkKind::Ellipse {
                bounds: mark_bounds,
            },
            MarkKind::Mosaic {
                bounds: mark_bounds,
                mode: MosaicMode::Pixel,
                strength: 6.,
            },
        ] {
            state.editing.scene = Scene::default();
            let id = state.editing.scene.add(kind.clone(), MarkStyle::default());
            // Grab handle 6 (bottom-left) in desktop space: (20, 95)
            let sw = Point { x: 20., y: 95. };
            assert_eq!(state.mark_cursor(sw), Some(IDC_SIZENESW));
            assert!(state.begin_mark_drag(sw));
            // Pull across right edge -> handle 4 (NWSE), then across top edge -> handle 2 (NESW).
            state.drag_mark(Point { x: 90., y: 90. });
            assert_eq!(
                state.editing.scene.mark(id).unwrap().bounds(),
                ui_rect(60., 15., 30., 25.)
            );
            assert_eq!(
                state.mark_cursor(Point { x: 90., y: 90. }),
                Some(IDC_SIZENWSE)
            );
            assert_eq!(state.cursor_for(Point { x: 90., y: 90. }), IDC_SIZENWSE);
            state.drag_mark(Point { x: 90., y: 55. });
            assert_eq!(
                state.editing.scene.mark(id).unwrap().bounds(),
                ui_rect(60., 5., 30., 10.)
            );
            assert_eq!(
                state.mark_cursor(Point { x: 90., y: 55. }),
                Some(IDC_SIZENESW)
            );
            // Cancel restores original bounds without creating an undo entry.
            state.cancel_pointer();
            assert_eq!(state.editing.scene.mark(id).unwrap().bounds(), mark_bounds);
            assert!(state.editing.scene.undo());
            assert!(state.editing.scene.marks().is_empty());

            // Repeat and commit: single undo step restores original bounds, and post-flip hit-test works.
            let id = state.editing.scene.add(kind, MarkStyle::default());
            assert!(state.begin_mark_drag(sw));
            state.drag_mark(Point { x: 60.5, y: 65.5 });
            assert_eq!(
                state.editing.scene.mark(id).unwrap().bounds(),
                ui_rect(60., 15., 2., 2.)
            );
            state.drag_mark(Point { x: 59.5, y: 64.5 });
            assert_eq!(
                state.editing.scene.mark(id).unwrap().bounds(),
                ui_rect(58., 13., 2., 2.)
            );
            state.drag_mark(Point { x: 95., y: 55. });
            state.commit_mark_drag();
            assert_eq!(
                state.editing.scene.mark(id).unwrap().bounds(),
                ui_rect(60., 5., 35., 10.)
            );
            assert_eq!(state.mark_handle_at(Point { x: 95., y: 55. }), Some(2));
            assert_eq!(
                state
                    .editing
                    .scene
                    .hit_test_or_selected(Point { x: 75., y: 10. }, 8.),
                Some(id)
            );
            assert!(state.editing.scene.undo());
            assert_eq!(state.editing.scene.mark(id).unwrap().bounds(), mark_bounds);
        }
    }

    #[test]
    fn recording_hud_excludes_its_windows_and_emits_start_pause_stop_cancel() -> Result<()> {
        let _desktop = crate::pin_window::NATIVE_WINDOW_TEST_LOCK.lock().unwrap();
        let monitor = monitors()?.remove(0);
        let region = ui_rect(monitor.bounds.x + 40., monitor.bounds.y + 40., 240., 160.);
        let mut hud = RecordingHud::new(region, true, false, 2, None)?;
        let handles = hud.handles();
        for handle in handles {
            let hwnd = HWND(handle as *mut _);
            let mut affinity = 0;
            unsafe {
                GetWindowDisplayAffinity(hwnd, &mut affinity)?;
            }
            assert_eq!(affinity, WDA_EXCLUDEFROMCAPTURE.0);
            assert!(unsafe { IsWindowVisible(hwnd).as_bool() });
        }
        assert_ne!(
            unsafe { GetWindowLongPtrW(HWND(handles[0] as *mut _), GWL_EXSTYLE) } as u32
                & WS_EX_TRANSPARENT.0,
            0
        );
        let toolbar = HWND(handles[1] as *mut _);
        for control in [
            RecordingControl::SystemAudio,
            RecordingControl::Microphone,
            RecordingControl::Format,
            RecordingControl::Begin,
        ] {
            let (pointer, before) = {
                let state = hud.state.borrow();
                let button = state.buttons.iter().find(|(_, c)| *c == control).unwrap().0;
                (
                    pointer_lparam(center(button)),
                    (
                        state.system_audio,
                        state.microphone,
                        state.encode_format,
                        state.pending,
                    ),
                )
            };
            unsafe {
                SendMessageW(toolbar, WM_MOUSEMOVE, Some(WPARAM(0)), Some(pointer));
            }
            assert_eq!(hud.state.borrow().hovered, Some(control));
            unsafe {
                SendMessageW(toolbar, WM_LBUTTONDOWN, Some(WPARAM(0)), Some(pointer));
            }
            {
                let state = hud.state.borrow();
                assert_eq!(
                    (
                        state.system_audio,
                        state.microphone,
                        state.encode_format,
                        state.pending
                    ),
                    before,
                );
            }
            unsafe {
                SendMessageW(toolbar, WM_LBUTTONUP, Some(WPARAM(0)), Some(pointer));
                SendMessageW(toolbar, WM_MOUSELEAVE, None, None);
            }
            assert_eq!(hud.state.borrow().hovered, None);
        }
        hud.state.borrow_mut().activate(RecordingControl::Begin)?;
        assert!(matches!(
            hud.poll().as_slice(),
            [crate::VisionEvent::RecordBegin {
                system_audio: false,
                microphone: true,
                encode_format: 0,
                ..
            }]
        ));
        hud.set_active(true);
        assert!(hud.state.borrow().pressed.is_none());
        assert!(hud.state.borrow().hovered.is_none());
        {
            let mut state = hud.state.borrow_mut();
            state.activate(RecordingControl::Pause)?;
            let now = Instant::now();
            state.started = Some(now - Duration::from_secs(10));
            state.pause_started = Some(now - Duration::from_secs(3));
            state.paused_elapsed = Duration::from_secs(2);
            assert_eq!(state.elapsed(), Duration::from_secs(5));
            state.activate(RecordingControl::Pause)?;
            state.activate(RecordingControl::Stop)?;
            state.activate(RecordingControl::Stop)?;
        }
        unsafe {
            SendMessageW(
                toolbar,
                WM_KEYDOWN,
                Some(WPARAM(VK_ESCAPE.0 as usize)),
                None,
            );
            SendMessageW(
                toolbar,
                WM_KEYDOWN,
                Some(WPARAM(VK_ESCAPE.0 as usize)),
                None,
            );
        }
        assert!(matches!(
            hud.poll().as_slice(),
            [
                crate::VisionEvent::RecordPause(true),
                crate::VisionEvent::RecordPause(false),
                crate::VisionEvent::RecordStop,
                crate::VisionEvent::RecordCancel,
            ]
        ));
        assert!(hud.closed());
        assert!(
            handles
                .iter()
                .all(|handle| !unsafe { IsWindowVisible(HWND(*handle as *mut _)).as_bool() })
        );
        drop(hud);
        assert!(
            handles
                .iter()
                .all(|handle| !unsafe { IsWindow(Some(HWND(*handle as *mut _))).as_bool() })
        );
        Ok(())
    }

    #[test]
    fn recording_toolbar_wraps_all_controls_inside_narrow_high_dpi_work_areas() -> Result<()> {
        let mut state = RecordingHudState {
            region: ui_rect(-800., 20., 300., 200.),
            work: ui_rect(-1000., -100., 640., 480.),
            scale: 4.,
            frame: HWND::default(),
            toolbar: HWND::default(),
            system_audio: true,
            microphone: false,
            encode_format: 0,
            active: false,
            pending: false,
            closed: false,
            started: None,
            pause_started: None,
            paused_elapsed: Duration::ZERO,
            position: Some(Point { x: 5000., y: 5000. }),
            drag: None,
            pressed: None,
            hovered: None,
            card: Rect::default(),
            buttons: Vec::new(),
            events: Vec::new(),
            wake: None,
        };
        for active in [false, true] {
            state.active = active;
            for scale in [1., 2., 4.] {
                state.scale = scale;
                for width in [240., 320., 640., 1280.] {
                    state.work.width = width;
                    let layout = state.toolbar_layout(120. * scale);
                    assert_eq!(layout.buttons.len(), if active { 3 } else { 5 });
                    for bounds in std::iter::once(layout.card)
                        .chain(std::iter::once(layout.status))
                        .chain(layout.buttons.iter().map(|(rect, _)| *rect))
                    {
                        assert!(bounds.x >= state.work.x && bounds.y >= state.work.y);
                        assert!(bounds.x + bounds.width <= state.work.x + state.work.width + 0.001);
                        assert!(
                            bounds.y + bounds.height <= state.work.y + state.work.height + 0.001
                        );
                    }
                    for (index, (button, _)) in layout.buttons.iter().enumerate() {
                        assert!(button.intersection(layout.status).is_none());
                        for (other, _) in &layout.buttons[index + 1..] {
                            assert!(button.intersection(*other).is_none());
                        }
                    }
                }
            }
            state.work.width = 320.;
            let (_, canvas) = state.toolbar_canvas()?;
            for &(button, control) in &state.buttons {
                assert!(button.x >= 0. && button.y >= 0.);
                assert!(button.x + button.width <= canvas.width);
                assert!(button.y + button.height <= canvas.height);
                assert_eq!(state.control_at(center(button)), Some(control));
            }
        }
        Ok(())
    }

    #[test]
    fn transparent_toolbar_compositing_preserves_underlying_image() {
        let mut image = CapturedImage {
            width: 2,
            height: 1,
            pixels: vec![10, 20, 30, 255, 40, 50, 60, 255],
        };
        let overlay = CapturedImage {
            width: 2,
            height: 1,
            pixels: vec![200, 200, 200, 0, 255, 0, 0, 255],
        };
        composite_image(&mut image, &overlay, 0, 0);
        assert_eq!(&image.pixels[..4], &[10, 20, 30, 255]);
        assert_eq!(&image.pixels[4..], &[255, 0, 0, 255]);
    }

    #[test]
    fn capture_toolbar_groups_promote_longshot_and_keep_all_tools_reachable() {
        let monitor = ui_rect(0., 0., 1920., 1080.);
        let mut state = test_state(monitor);
        state.selection = Some(ui_rect(260., 180., 760., 360.));
        state.enter_editing(monitor);

        let layout = state.toolbar_layout().unwrap();
        assert_eq!(layout.bar_dividers.len(), 3);
        assert!(layout.bar.width / layout.scale < 740.);
        assert!(layout.bar.intersection(state.selection.unwrap()).is_none());

        let bar_tools: Vec<ToolbarIcon> = layout
            .bar_items
            .iter()
            .filter_map(|&(item, _)| match item {
                CaptureBarItem::Tool(tool) => Some(tool),
                CaptureBarItem::More => None,
            })
            .collect();
        let mosaic_idx = bar_tools
            .iter()
            .position(|&tool| tool == ToolbarIcon::Mosaic)
            .unwrap();
        assert_eq!(bar_tools.get(mosaic_idx + 1), Some(&ToolbarIcon::Privacy));
        let longshot_idx = bar_tools
            .iter()
            .position(|&tool| tool == ToolbarIcon::Longshot)
            .unwrap();
        assert_eq!(bar_tools.get(longshot_idx + 1), Some(&ToolbarIcon::Record));
        assert_eq!(ToolbarIcon::Privacy.title(), "隐私遮挡");
        assert_eq!(ToolbarIcon::Privacy.action(), None);
        assert_eq!(
            state.capture_item_tooltip(CaptureBarItem::Tool(ToolbarIcon::Privacy)),
            "隐私遮挡"
        );

        let pen_rect = layout.tool_rect(ToolbarIcon::Pen).unwrap();
        let longshot_rect = layout.tool_rect(ToolbarIcon::Longshot).unwrap();
        let copy_rect = layout.tool_rect(ToolbarIcon::Copy).unwrap();
        assert!(longshot_rect.width > pen_rect.width * 2.5);
        assert!(copy_rect.width > pen_rect.width);
        assert!(
            state
                .capture_item_tooltip(CaptureBarItem::Tool(ToolbarIcon::Longshot))
                .contains("(L)")
        );
        assert!(
            state
                .capture_item_tooltip(CaptureBarItem::Tool(ToolbarIcon::Copy))
                .contains("Enter")
        );
        assert!(
            state
                .capture_item_tooltip(CaptureBarItem::Tool(ToolbarIcon::Cancel))
                .contains("Esc")
        );

        for (index, &(_, a)) in layout.bar_items.iter().enumerate() {
            assert_eq!(layout.bar.intersection(a), Some(a));
            for &(_, b) in &layout.bar_items[index + 1..] {
                assert!(a.intersection(b).is_none());
            }
        }

        let mut reachable = Vec::new();
        for &(item, rect) in &layout.bar_items {
            if let CaptureBarItem::Tool(tool) = item {
                assert_eq!(state.tool_at(center(rect)), Some(tool));
                reachable.push(tool);
            }
        }
        let more_btn = center(state.more_toggle_rect().unwrap());
        assert!(state.more_toggle_at(more_btn));
        assert!(state.press_control(more_btn));
        assert_eq!(state.release_control(more_btn), (true, None));
        assert!(state.editing.more_open);

        let opened = state.toolbar_layout().unwrap();
        let more_panel = opened.more.unwrap();
        assert_eq!(opened.more_dividers.len(), 0);
        assert!(more_panel.intersection(opened.bar).is_none());
        assert!(more_panel.intersection(state.selection.unwrap()).is_none());
        assert!(
            opened
                .more_items
                .iter()
                .all(|&(tool, _)| tool != ToolbarIcon::Record)
        );
        for (index, &(tool, rect)) in opened.more_items.iter().enumerate() {
            assert_eq!(more_panel.intersection(rect), Some(rect));
            assert_eq!(state.tool_at(center(rect)), Some(tool));
            for &(_, other) in &opened.more_items[index + 1..] {
                assert!(rect.intersection(other).is_none());
            }
            reachable.push(tool);
        }
        for tool in CAPTURE_TOOLS {
            assert!(
                reachable.contains(&tool),
                "Missing reachable toolbar path for {tool:?}"
            );
        }

        let eraser_pt = center(state.tool_rect_for(ToolbarIcon::Eraser).unwrap());
        assert!(state.press_control(eraser_pt));
        assert_eq!(state.release_control(eraser_pt), (true, None));
        assert_eq!(state.editing.tool, Some(ToolbarIcon::Eraser));
        assert!(!state.editing.more_open);
        assert!(
            state
                .capture_item_tooltip(CaptureBarItem::More)
                .contains("橡皮擦")
        );

        let record_pt = center(state.tool_rect_for(ToolbarIcon::Record).unwrap());
        assert!(state.press_control(record_pt));
        assert_eq!(
            state.release_control(record_pt),
            (true, Some(ToolbarIcon::Record))
        );

        assert!(state.press_control(more_btn));
        assert_eq!(state.release_control(more_btn), (true, None));
        assert!(state.editing.more_open);
        assert!(!state.press_control(Point { x: 10., y: 10. }));
        assert!(!state.editing.more_open);
    }

    #[test]
    fn capture_toolbar_customization_privacy_and_hidden_shortcuts_work() -> Result<()> {
        let monitor = ui_rect(-1280., -80., 1280., 720.);
        let mut state = test_state(monitor);
        state.monitors[0].0.dpi = 144;
        state.selection = Some(ui_rect(-1040., 80., 520., 240.));
        state.enter_editing(monitor);

        // Move Record to the front, move Eraser to primary, move Privacy and Longshot to More,
        // and verify pinned tools (Record/Copy/Cancel) cannot be hidden in More.
        state.toolbar =
            CaptureToolbarConfig::from_config(&orbment_core::config::VisionCaptureToolbarConfig {
                primary: vec![
                    "record".into(),
                    "eraser".into(),
                    "rectangle".into(),
                    "pen".into(),
                    "arrow".into(),
                    "text".into(),
                    "mosaic".into(),
                    "undo".into(),
                    "ocr".into(),
                    "quick_ask".into(),
                    "pin".into(),
                    "save".into(),
                ],
                more: vec![
                    "privacy".into(),
                    "longshot".into(),
                    "circle".into(),
                    "serial".into(),
                    "copy".into(),
                    "cancel".into(),
                ],
            });
        let layout = state.toolbar_layout().unwrap();
        assert_eq!(
            layout.bar_items[0].0,
            CaptureBarItem::Tool(ToolbarIcon::Record)
        );
        assert!(layout.tool_rect(ToolbarIcon::Copy).is_some());
        assert!(layout.tool_rect(ToolbarIcon::Cancel).is_some());
        assert!(layout.tool_rect(ToolbarIcon::Eraser).is_some());
        assert!(layout.tool_rect(ToolbarIcon::Privacy).is_none());
        assert!(layout.tool_rect(ToolbarIcon::Longshot).is_none());

        // Hidden Longshot remains triggered by shortcut L.
        let history = SelectionHistory::default();
        assert_eq!(
            state.key_down(0x4c, false, false, monitor, &history),
            Some(CaptureKey::Image(CaptureAction::Longshot))
        );

        // Privacy in More supports hover, tooltip, pressed and cancel-on-leave without finishing.
        state.editing.more_open = true;
        let opened = state.toolbar_layout().unwrap();
        let privacy_rect = opened.tool_rect(ToolbarIcon::Privacy).unwrap();
        let privacy_pt = center(privacy_rect);
        assert_eq!(state.tool_at(privacy_pt), Some(ToolbarIcon::Privacy));
        assert_eq!(
            opened.hovered_item(privacy_pt),
            Some((CaptureBarItem::Tool(ToolbarIcon::Privacy), privacy_rect))
        );
        assert_eq!(
            state.capture_item_tooltip(CaptureBarItem::Tool(ToolbarIcon::Privacy)),
            "隐私遮挡"
        );
        assert!(state.press_control(privacy_pt));
        assert_eq!(state.editing.pressed_tool, Some(ToolbarIcon::Privacy));
        assert_eq!(
            state.release_control(Point { x: -1270., y: -70. }),
            (true, None)
        );
        assert_eq!(state.editing.pressed_tool, None);
        assert!(!state.finished);
        assert!(state.events.is_empty());

        // Privacy shield icon renders visible pixels in warm-white toolbar theme.
        let mut icon_canvas = UiCanvas::new(32, 32)?;
        icon_canvas.icon(ToolbarIcon::Privacy, 4., 4., CAPTURE_TEXT_PRIMARY);
        assert!(
            icon_canvas
                .image()
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[3] > 200)
        );

        // Moving all tools into primary hides the More button and keeps layout inside narrow monitors.
        state.toolbar =
            CaptureToolbarConfig::from_config(&orbment_core::config::VisionCaptureToolbarConfig {
                primary: orbment_core::config::CAPTURE_TOOLBAR_DEFAULT_PRIMARY
                    .iter()
                    .chain(orbment_core::config::CAPTURE_TOOLBAR_DEFAULT_MORE.iter())
                    .map(|&id| id.to_owned())
                    .collect(),
                more: Vec::new(),
            });
        let all_primary = state.toolbar_layout().unwrap();
        assert!(all_primary.more_toggle_rect().is_none());
        assert!(all_primary.more.is_none());
        assert_eq!(monitor.intersection(all_primary.bar), Some(all_primary.bar));
        for tool in CAPTURE_TOOLS {
            assert!(all_primary.tool_rect(tool).is_some(), "Missing {tool:?}");
        }
        Ok(())
    }

    #[test]
    fn capture_toolbar_stays_outside_selection_across_dpi_narrow_negative_and_multi_monitor() {
        let cases = [
            // Standard 1080p at 125%, 150%, 200% DPI: below, above, tall-right, tall-left
            (
                ui_rect(0., 0., 1920., 1080.),
                96u32,
                ui_rect(300., 200., 600., 300.),
                true,
                true,
            ),
            (
                ui_rect(0., 0., 1920., 1080.),
                144,
                ui_rect(300., 760., 700., 300.),
                true,
                true,
            ),
            (
                ui_rect(0., 0., 1920., 1080.),
                192,
                ui_rect(100., 0., 400., 1080.),
                true,
                true,
            ),
            (
                ui_rect(0., 0., 1920., 1080.),
                192,
                ui_rect(1420., 0., 400., 1080.),
                true,
                true,
            ),
            (
                ui_rect(0., 0., 1920., 1080.),
                192,
                ui_rect(100., 0., 800., 1080.),
                true,
                true,
            ),
            (
                ui_rect(0., 0., 1920., 1080.),
                144,
                ui_rect(1300., 0., 620., 1080.),
                true,
                true,
            ),
            // Narrow and small high-DPI monitors
            (
                ui_rect(0., 0., 640., 480.),
                96,
                ui_rect(80., 40., 320., 120.),
                true,
                true,
            ),
            (
                ui_rect(0., 0., 640., 480.),
                144,
                ui_rect(80., 60., 320., 140.),
                false,
                true,
            ),
            (
                ui_rect(0., 0., 480., 360.),
                192,
                ui_rect(40., 30., 200., 100.),
                true,
                false,
            ),
            // Negative-coordinate secondary monitor
            (
                ui_rect(-1920., -200., 1920., 1080.),
                144,
                ui_rect(-1500., -80., 640., 320.),
                true,
                true,
            ),
            // Fullscreen selection fallback keeps everything inside monitor bounds
            (
                ui_rect(-1920., -200., 1920., 1080.),
                144,
                ui_rect(-1920., -200., 1920., 1080.),
                true,
                false,
            ),
        ];

        for (monitor_rect, dpi, selection, more_open, must_avoid_selection) in cases {
            let mut state = test_state(monitor_rect);
            state.monitors[0].0.dpi = dpi;
            state.selection = Some(selection);
            state.enter_editing(monitor_rect);
            state.editing.tool = Some(ToolbarIcon::Pen);
            state.editing.more_open = more_open;

            let layout = state.toolbar_layout().unwrap();
            let mut surfaces = vec![layout.bar, layout.properties];
            if let Some(more) = layout.more {
                surfaces.push(more);
            }
            for surface in &surfaces {
                assert!(surface.x >= monitor_rect.x - 0.001);
                assert!(surface.y >= monitor_rect.y - 0.001);
                assert!(surface.x + surface.width <= monitor_rect.x + monitor_rect.width + 0.001);
                assert!(surface.y + surface.height <= monitor_rect.y + monitor_rect.height + 0.001);
                if must_avoid_selection {
                    assert!(
                        surface.intersection(selection).is_none(),
                        "Surface {surface:?} overlapped selection {selection:?} on {monitor_rect:?} @ {dpi} DPI"
                    );
                }
            }
            for (index, &a) in surfaces.iter().enumerate() {
                for &b in &surfaces[index + 1..] {
                    assert!(a.intersection(b).is_none());
                }
            }

            let assert_inside = |container: Rect, item: Rect| {
                // Compare edges, avoiding precision loss when subtracting fractional DPI offsets.
                assert!(
                    item.x >= container.x - 1e-7
                        && item.y >= container.y - 1e-7
                        && item.x + item.width <= container.x + container.width + 1e-7
                        && item.y + item.height <= container.y + container.height + 1e-7,
                    "{item:?} is outside {container:?}"
                );
            };
            for &(item, rect) in &layout.bar_items {
                assert_inside(layout.bar, rect);
                match item {
                    CaptureBarItem::Tool(tool) => {
                        assert_eq!(state.tool_at(center(rect)), Some(tool))
                    }
                    CaptureBarItem::More => assert!(state.more_toggle_at(center(rect))),
                }
            }
            if let Some(more) = layout.more {
                for &(tool, rect) in &layout.more_items {
                    assert_inside(more, rect);
                    assert_eq!(state.tool_at(center(rect)), Some(tool));
                }
            }
            for &(index, rect) in &layout.style_items {
                assert_inside(layout.properties, rect);
                assert_eq!(state.style_at(center(rect)), Some(index));
            }
        }

        // Multi-monitor: selection on negative-coordinate monitor uses its own DPI and bounds
        let left = ui_rect(-1920., -120., 1920., 1080.);
        let right = ui_rect(0., 0., 1920., 1080.);
        let mut state = test_state(left);
        state.monitors[0].0.dpi = 144;
        state.monitors.push((
            Monitor {
                handle: 1,
                bounds: right,
                dpi: 96,
                name: "Right".into(),
                hdr: false,
            },
            Arc::new(CapturedImage {
                width: 1,
                height: 1,
                pixels: vec![0; 4],
            }),
        ));
        let sel = ui_rect(-1400., 80., 600., 280.);
        state.selection = Some(sel);
        state.enter_editing(ui_rect(-1920., -120., 3840., 1200.));
        let layout = state.toolbar_layout().unwrap();
        assert_eq!(layout.scale, 1.5);
        assert_eq!(left.intersection(layout.bar), Some(layout.bar));
        assert!(right.intersection(layout.bar).is_none());
        assert!(layout.bar.intersection(sel).is_none());
    }

    #[test]
    fn capture_warm_white_theme_renders_selection_toolbar_badge_and_longshot_hint() -> Result<()> {
        let monitor = ui_rect(-1200., -100., 1200., 800.);
        let mut state = test_state(monitor);
        state.monitors[0].0.dpi = 144;
        state.selection = None;
        state.longshot_on_release = true;

        let mut frame = CapturedImage {
            width: monitor.width as u32,
            height: monitor.height as u32,
            pixels: vec![0; (monitor.width * monitor.height) as usize * 4],
        };
        state.paint_controls(&mut frame, monitor)?;
        let expected_panel_bgra = CAPTURE_PANEL_BG.to_le_bytes();
        let expected_accent_bgra = CAPTURE_ACCENT.to_le_bytes();
        let expected_selected_bgra = CAPTURE_SELECTED_BG.to_le_bytes();
        assert!(
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[0..3] == expected_panel_bgra[0..3] && p[3] >= 245)
        );
        assert!(
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[0..3] == expected_accent_bgra[0..3] && p[3] > 0)
        );

        let selection = ui_rect(-960., 120., 560., 260.);
        state.longshot_on_release = false;
        state.selection = Some(selection);
        state.enter_editing(monitor);
        state.editing.tool = Some(ToolbarIcon::Pen);
        state.editing.more_open = true;
        let longshot_center = center(state.tool_rect_for(ToolbarIcon::Longshot).unwrap());
        state.cursor = longshot_center;

        frame.pixels.fill(0);
        state.paint_controls(&mut frame, monitor)?;

        let pixel_at = |image: &CapturedImage, x: f64, y: f64| -> [u8; 4] {
            let lx = (x - monitor.x).round() as usize;
            let ly = (y - monitor.y).round() as usize;
            let idx = (ly * image.width as usize + lx) * 4;
            image.pixels[idx..idx + 4].try_into().unwrap()
        };
        // Selection border uses warm-white teal accent (#186a5b)
        assert_eq!(
            pixel_at(&frame, selection.x + 120., selection.y),
            expected_accent_bgra
        );
        // Toolbar panel background uses warm white (#fdfcf9)
        let layout = state.toolbar_layout().unwrap();
        assert_eq!(
            pixel_at(
                &frame,
                layout.bar.x + layout.bar.width / 2.,
                layout.bar.y + 3. * layout.scale
            ),
            expected_panel_bgra
        );
        // Selected Pen button uses light green (#e6ede6)
        let pen_rect = layout.tool_rect(ToolbarIcon::Pen).unwrap();
        assert_eq!(
            pixel_at(
                &frame,
                pen_rect.x + pen_rect.width / 2.,
                pen_rect.y + 3. * layout.scale
            ),
            expected_selected_bgra
        );
        // Copy primary button uses solid emerald accent (#186a5b)
        let copy_rect = layout.tool_rect(ToolbarIcon::Copy).unwrap();
        assert_eq!(
            pixel_at(
                &frame,
                copy_rect.x + copy_rect.width / 2.,
                copy_rect.y + 3. * layout.scale
            ),
            expected_accent_bgra
        );
        // Hover tooltip fits inside monitor without colliding with toolbar surfaces
        let tip_text = render_ui_text(
            &state.capture_item_tooltip(CaptureBarItem::Tool(ToolbarIcon::Longshot)),
            13.5 * layout.scale,
            true,
            CAPTURE_TEXT_PRIMARY,
        )?;
        let stack_top = layout
            .bar
            .y
            .min(layout.more.unwrap().y)
            .min(layout.properties.y);
        let stack_bottom = (layout.bar.y + layout.bar.height)
            .max(layout.more.unwrap().y + layout.more.unwrap().height)
            .max(layout.properties.y + layout.properties.height);
        let tip_rect = capture_tooltip_bounds(
            &tip_text,
            layout.tool_rect(ToolbarIcon::Longshot).unwrap(),
            stack_top,
            stack_bottom,
            layout.scale,
            monitor,
        );
        assert_eq!(monitor.intersection(tip_rect), Some(tip_rect));
        assert!(tip_rect.intersection(layout.bar).is_none());
        assert!(tip_rect.intersection(layout.more.unwrap()).is_none());
        assert!(tip_rect.intersection(layout.properties).is_none());
        Ok(())
    }

    #[test]
    fn annotation_sweeps_restore_the_backdrop_and_keep_selection_clipping() -> Result<()> {
        // Exercise changing directions, moving back over the old border, and
        // clipping at each edge, on a monitor with a negative desktop origin.
        let screen = ui_rect(-640., -40., 640., 440.);
        let mut state = test_state(screen);
        let source = Arc::get_mut(&mut state.monitors[0].1).unwrap();
        for (i, pixel) in source.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel.copy_from_slice(&[i as u8, (i >> 8) as u8, 185, 255]);
        }
        state.selection = Some(ui_rect(-577., 12., 491., 321.));
        state.enter_editing(screen);
        state.editing.scene.add(
            MarkKind::Rectangle {
                bounds: ui_rect(101., 84., 151., 167.),
            },
            MarkStyle::default(),
        );
        state.cursor = Point { x: -900., y: -200. };
        let (monitor, source) = &state.monitors[0];
        let monitor = monitor.clone();
        let source = source.clone();
        for (tool, fill) in [
            (ToolbarIcon::Rectangle, false),
            (ToolbarIcon::Rounded, true),
            (ToolbarIcon::Rounded, false),
            (ToolbarIcon::Circle, false),
            (ToolbarIcon::Circle, true),
            (ToolbarIcon::Arrow, false),
            (ToolbarIcon::Pen, false),
            (ToolbarIcon::Mosaic, false),
        ] {
            state.editing.tool = Some(tool);
            state.editing.style.fill = fill;
            state.editing.style.argb = 0x9e11b273;
            state.editing.style.width = 9.;
            state.editing.points = vec![Point { x: 127., y: 115. }];
            let preview = state.mark_preview(&monitor)?.unwrap();
            let mut scratch = source.as_ref().clone();
            let (clean, overlays) = preview.prepare(&source, &mut scratch)?;
            let mut controls = Vec::new();
            state.paint_controls_cached(&mut scratch, screen, Some(&mut controls))?;
            let background = scratch.clone();
            let mut displayed = background.clone();
            for (x, y) in [
                (451., 293.),
                (129., 118.),
                (491., 321.),
                (6., 287.),
                (0., 0.),
                (452., 65.),
                (227., 115.),
            ] {
                state.annotation_point(Point {
                    x: x - 577.,
                    y: y + 12.,
                });
                if tool != ToolbarIcon::Pen {
                    assert_eq!(state.editing.points.len(), 2);
                }
                let preview = state.mark_preview(&monitor)?.unwrap();
                let regions = preview.regions();
                preview.paint(&clean, &overlays, &mut scratch, &regions)?;
                state.paint_controls_cached(&mut scratch, screen, Some(&mut controls))?;
                // Model the actual CopyResource and per-band UpdateSubresource writes.
                displayed.pixels.copy_from_slice(&background.pixels);
                for area in &regions {
                    for row in area.top..area.bottom {
                        let start = ((row * source.width + area.left) * 4) as usize;
                        let end = ((row * source.width + area.right) * 4) as usize;
                        let local = preview.offset(area.left, row);
                        displayed.pixels[start..end]
                            .copy_from_slice(&scratch.pixels[local..local + end - start]);
                    }
                }
                let mut expected = source.as_ref().clone();
                let (kind, style) = state.pending_mark().unwrap();
                let scene = &state.editing.scene;
                let mark = scene.pending_mark(kind, style);
                let layer = scene.render_scene(
                    &source.crop(preview.clip)?,
                    None,
                    Some(&mark),
                    Some(mark.id),
                )?;
                blit_opaque(&mut expected, &layer, 63, 52);
                state.paint_controls(&mut expected, screen)?;
                let mismatch = displayed
                    .pixels
                    .iter()
                    .zip(&expected.pixels)
                    .position(|(a, b)| a != b);
                assert_eq!(mismatch, None, "end={x},{y} fill={fill} tool={tool:?}");
            }
            state.cancel_pointer();
            assert!(state.mark_preview(&monitor)?.is_none());
        }
        Ok(())
    }
    #[test]
    fn rectangle_release_keeps_the_final_position_and_one_undo_entry() {
        let bounds = ui_rect(-640., 80., 640., 480.);
        let mut state = test_state(bounds);
        state.enter_editing(bounds);
        state.editing.tool = Some(ToolbarIcon::Rectangle);
        state.editing.points = vec![Point { x: 10., y: 20. }];
        for x in 20..300 {
            state.annotation_point(Point {
                x: f64::from(x) - 640.,
                y: 220.,
            });
        }
        assert_eq!(state.editing.points.len(), 2);
        state.finish_pointer_edit(Point { x: -115., y: 412. });
        let scene = &mut state.editing.scene;
        assert_eq!(scene.marks().len(), 1);
        assert_eq!(scene.marks()[0].bounds(), ui_rect(10., 20., 515., 312.));
        assert!(scene.undo());
        assert!(scene.marks().is_empty());
        assert!(scene.redo());
        assert_eq!(scene.marks().len(), 1);
    }

    #[test]
    fn non_top_mark_drag_and_resize_preview_matches_full_render_pixel_for_pixel() -> Result<()> {
        let screen = ui_rect(-640., -40., 640., 440.);
        let mut state = test_state(screen);
        state.monitors[0].0.dpi = 144;
        let source = Arc::get_mut(&mut state.monitors[0].1).unwrap();
        for (i, pixel) in source.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel.copy_from_slice(&[
                (i * 3) as u8,
                ((i >> 4) * 5 + 31) as u8,
                ((i >> 8) * 7 + 97) as u8,
                255,
            ]);
        }
        let selection = ui_rect(-577., 12., 491., 321.);
        state.selection = Some(selection);
        state.enter_editing(screen);
        state.cursor = Point { x: -900., y: -200. };
        let (monitor, source) = (state.monitors[0].0.clone(), state.monitors[0].1.clone());

        let cases = [
            (
                "rect_outline",
                MarkKind::Rectangle {
                    bounds: ui_rect(64., 54., 132., 88.),
                },
                MarkStyle {
                    argb: 0xb8e03b2d,
                    width: 6.,
                    fill: false,
                    ..Default::default()
                },
            ),
            (
                "rect_fill",
                MarkKind::Rectangle {
                    bounds: ui_rect(64., 54., 132., 88.),
                },
                MarkStyle {
                    argb: 0x90d93829,
                    width: 5.,
                    fill: true,
                    ..Default::default()
                },
            ),
            (
                "rounded_fill",
                MarkKind::RoundedRectangle {
                    bounds: ui_rect(60., 50., 140., 96.),
                    radius: 18.,
                },
                MarkStyle {
                    argb: 0x9611a86d,
                    width: 5.,
                    fill: true,
                    ..Default::default()
                },
            ),
            (
                "ellipse_outline",
                MarkKind::Ellipse {
                    bounds: ui_rect(58., 48., 156., 104.),
                },
                MarkStyle {
                    argb: 0xa82266dd,
                    width: 7.,
                    fill: false,
                    ..Default::default()
                },
            ),
            (
                "arrow_comment",
                MarkKind::Arrow {
                    points: vec![Point { x: 40., y: 60. }, Point { x: 220., y: 150. }],
                    comment: Some(ArrowComment {
                        text: "Drag".into(),
                        ..Default::default()
                    }),
                },
                MarkStyle {
                    argb: 0xb0cc4411,
                    width: 6.,
                    ..Default::default()
                },
            ),
            (
                "brush_multi",
                MarkKind::Brush {
                    points: vec![
                        Point { x: 42., y: 48. },
                        Point { x: 118., y: 84. },
                        Point { x: 186., y: 152. },
                        Point { x: 264., y: 204. },
                    ],
                },
                MarkStyle {
                    argb: 0xa4cc22aa,
                    width: 8.,
                    ..Default::default()
                },
            ),
            (
                "text",
                MarkKind::Text {
                    position: Point { x: 70., y: 64. },
                    text: "Layer".into(),
                    angle: 0.25,
                },
                MarkStyle {
                    argb: 0xd0ee2233,
                    ..Default::default()
                },
            ),
            (
                "mosaic",
                MarkKind::Mosaic {
                    bounds: ui_rect(76., 66., 92., 70.),
                    mode: MosaicMode::Pixel,
                    strength: 10.,
                },
                MarkStyle::default(),
            ),
        ];

        for (label, target_kind, target_style) in cases {
            state.editing.scene = Scene::default();
            // Lower marks include a mosaic to verify underlay preservation.
            let lower_id = state.editing.scene.add(
                MarkKind::Mosaic {
                    bounds: ui_rect(12., 18., 110., 90.),
                    mode: MosaicMode::Pixel,
                    strength: 8.,
                },
                MarkStyle::default(),
            );
            let target_id = state.editing.scene.add(target_kind, target_style);
            let over_rect_id = state.editing.scene.add(
                MarkKind::Rectangle {
                    bounds: ui_rect(150., 80., 160., 120.),
                },
                MarkStyle {
                    argb: 0x8020b860,
                    fill: true,
                    width: 4.,
                    ..Default::default()
                },
            );
            state.editing.scene.add(
                MarkKind::Highlighter {
                    points: vec![Point { x: 90., y: 130. }, Point { x: 340., y: 150. }],
                },
                MarkStyle {
                    argb: 0x5affe020,
                    width: 18.,
                    ..Default::default()
                },
            );
            state.editing.scene.add(
                MarkKind::Sequence {
                    center: Point { x: 240., y: 140. },
                    number: 3,
                    radius: 14.,
                },
                MarkStyle {
                    argb: 0xd8186a5b,
                    ..Default::default()
                },
            );
            state.editing.scene.add(
                MarkKind::Arrow {
                    points: vec![Point { x: 170., y: 230. }, Point { x: 310., y: 70. }],
                    comment: Some(ArrowComment {
                        text: "Top".into(),
                        ..Default::default()
                    }),
                },
                MarkStyle {
                    argb: 0xb8aa33cc,
                    width: 4.,
                    ..Default::default()
                },
            );
            state.editing.scene.add(
                MarkKind::Text {
                    position: Point { x: 210., y: 180. },
                    text: "Over".into(),
                    angle: -0.3,
                },
                MarkStyle {
                    argb: 0xc8222299,
                    ..Default::default()
                },
            );
            // Distant non-overlapping overlay verifies bounds culling does not corrupt pixels.
            state.editing.scene.add(
                MarkKind::Ellipse {
                    bounds: ui_rect(410., 250., 60., 50.),
                },
                MarkStyle {
                    argb: 0xaaee8811,
                    fill: true,
                    ..Default::default()
                },
            );

            let initial_export = state
                .editing
                .scene
                .render(&source.crop(state.local_rect_selection(&monitor).unwrap())?)?;
            let target_before = state.editing.scene.mark(target_id).unwrap().clone();
            let hit = match &target_before.kind {
                MarkKind::Arrow { points, .. } | MarkKind::Brush { points } => points[0],
                MarkKind::Text { position, .. } => Point {
                    x: position.x + 4.,
                    y: position.y + 4.,
                },
                _ => {
                    let b = target_before.bounds();
                    Point {
                        x: b.x + b.width * 0.5,
                        y: b.y,
                    }
                }
            };
            let grab = Point {
                x: selection.x + hit.x,
                y: selection.y + hit.y,
            };
            state.editing.scene.select(hit, 8.);
            assert_eq!(state.editing.scene.selected(), Some(target_id));
            state.editing.mark_drag = Some(MarkDrag::Move {
                last: state.mark_point(grab),
            });
            state.editing.scene.begin_edit();

            let preview = state.mark_preview(&monitor)?.unwrap();
            assert_eq!(preview.under.len(), 1);
            assert_eq!(preview.under[0].id, lower_id);
            assert_eq!(preview.over.len(), 6);
            assert_eq!(preview.over[0].id, over_rect_id);
            let mut scratch = source.as_ref().clone();
            let (clean, overlays) = preview.prepare(&source, &mut scratch)?;
            let mut controls = Vec::new();
            state.paint_controls_cached(&mut scratch, screen, Some(&mut controls))?;
            let background = scratch.clone();
            let mut displayed = background.clone();

            let drag_steps = [
                // Move over semi-transparent overlays and sequence/text/arrow.
                Point {
                    x: grab.x + 115.,
                    y: grab.y + 52.,
                },
                // Move to clip edges where selection border and handles overlap.
                Point {
                    x: selection.x - 10.,
                    y: selection.y - 6.,
                },
                // Move completely outside the clip to exercise empty dirty regions.
                Point {
                    x: selection.x + 900.,
                    y: selection.y + 700.,
                },
                // Return over the lower mosaic and upper overlays.
                Point {
                    x: grab.x + 64.,
                    y: grab.y + 38.,
                },
            ];
            for (step, point) in drag_steps.into_iter().enumerate() {
                state.drag_mark(point);
                let preview = state.mark_preview(&monitor)?.unwrap();
                let regions = preview.regions();
                if !regions.is_empty() {
                    preview.paint(&clean, &overlays, &mut scratch, &regions)?;
                    state.paint_controls_cached(&mut scratch, screen, Some(&mut controls))?;
                }
                displayed.pixels.copy_from_slice(&background.pixels);
                for area in &regions {
                    for row in area.top..area.bottom {
                        let start = ((row * source.width + area.left) * 4) as usize;
                        let end = ((row * source.width + area.right) * 4) as usize;
                        let local = preview.offset(area.left, row);
                        displayed.pixels[start..end]
                            .copy_from_slice(&scratch.pixels[local..local + end - start]);
                    }
                }
                let mut expected = source.as_ref().clone();
                let layer = state.editing.scene.render_scene(
                    &source.crop(preview.clip)?,
                    None,
                    None,
                    Some(target_id),
                )?;
                blit_opaque(
                    &mut expected,
                    &layer,
                    preview.clip.x as usize,
                    preview.clip.y as usize,
                );
                state.paint_controls(&mut expected, screen)?;
                let mismatch = displayed
                    .pixels
                    .iter()
                    .zip(&expected.pixels)
                    .position(|(a, b)| a != b);
                assert_eq!(mismatch, None, "move case={label} step={step}");
            }

            // Resize via handle while keeping the same non-top z-order and cached backdrop.
            let original = state.editing.scene.mark(target_id).unwrap().clone();
            let handle = original.control_points().len().saturating_sub(1).min(4);
            let origin = original.control_points()[handle];
            state.editing.mark_drag = Some(MarkDrag::Handle {
                handle,
                active_handle: handle,
                origin,
                original: Box::new(original),
            });
            for (step, point) in [
                Point {
                    x: selection.x + 360.,
                    y: selection.y + 245.,
                },
                Point {
                    x: selection.x + 20.,
                    y: selection.y + 18.,
                },
                Point {
                    x: selection.x + 195.,
                    y: selection.y + 135.,
                },
            ]
            .into_iter()
            .enumerate()
            {
                state.drag_mark(point);
                let preview = state.mark_preview(&monitor)?.unwrap();
                let regions = preview.regions();
                preview.paint(&clean, &overlays, &mut scratch, &regions)?;
                state.paint_controls_cached(&mut scratch, screen, Some(&mut controls))?;
                displayed.pixels.copy_from_slice(&background.pixels);
                for area in &regions {
                    for row in area.top..area.bottom {
                        let start = ((row * source.width + area.left) * 4) as usize;
                        let end = ((row * source.width + area.right) * 4) as usize;
                        let local = preview.offset(area.left, row);
                        displayed.pixels[start..end]
                            .copy_from_slice(&scratch.pixels[local..local + end - start]);
                    }
                }
                let mut expected = source.as_ref().clone();
                let layer = state.editing.scene.render_scene(
                    &source.crop(preview.clip)?,
                    None,
                    None,
                    Some(target_id),
                )?;
                blit_opaque(
                    &mut expected,
                    &layer,
                    preview.clip.x as usize,
                    preview.clip.y as usize,
                );
                state.paint_controls(&mut expected, screen)?;
                let mismatch = displayed
                    .pixels
                    .iter()
                    .zip(&expected.pixels)
                    .position(|(a, b)| a != b);
                assert_eq!(mismatch, None, "resize case={label} step={step}");
            }

            state.commit_mark_drag();
            assert_eq!(state.editing.scene.marks()[1].id, target_id);
            assert!(state.editing.scene.undo());
            assert_eq!(state.editing.scene.mark(target_id), Some(&target_before));
            let restored_export = state
                .editing
                .scene
                .render(&source.crop(state.local_rect_selection(&monitor).unwrap())?)?;
            assert_eq!(restored_export.pixels, initial_export.pixels);
        }
        Ok(())
    }

    #[test]
    fn non_top_mark_preview_with_inside_controls_and_overlapping_regions_matches_full_render()
    -> Result<()> {
        // Full-monitor selection places the badge and toolbar inside the selection,
        // overlapping both the dragged lower mark and semi-transparent upper marks.
        let screen = ui_rect(0., 0., 720., 460.);
        let mut state = test_state(screen);
        let source = Arc::get_mut(&mut state.monitors[0].1).unwrap();
        for (i, pixel) in source.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel.copy_from_slice(&[(i * 11) as u8, (i * 7 + 50) as u8, 210, 255]);
        }
        state.selection = Some(screen);
        state.enter_editing(screen);
        state.cursor = Point { x: -50., y: -50. };
        let (monitor, source) = (state.monitors[0].0.clone(), state.monitors[0].1.clone());

        let arrow_id = state.editing.scene.add(
            MarkKind::Arrow {
                points: vec![Point { x: 40., y: 30. }, Point { x: 520., y: 390. }],
                comment: Some(ArrowComment {
                    text: "Diagonal".into(),
                    ..Default::default()
                }),
            },
            MarkStyle {
                argb: 0x88dd3322,
                width: 14.,
                ..Default::default()
            },
        );
        state.editing.scene.add(
            MarkKind::Spotlight {
                bounds: ui_rect(120., 80., 360., 220.),
                outside_argb: 0x66102030,
            },
            MarkStyle::default(),
        );
        state.editing.scene.add(
            MarkKind::Rectangle {
                bounds: ui_rect(200., 160., 420., 260.),
            },
            MarkStyle {
                argb: 0x7022aa66,
                fill: true,
                ..Default::default()
            },
        );
        assert_eq!(
            state.editing.scene.select(Point { x: 40., y: 30. }, 8.),
            Some(arrow_id)
        );
        state.editing.mark_drag = Some(MarkDrag::Move {
            last: Point { x: 40., y: 30. },
        });
        state.editing.scene.begin_edit();

        let preview = state.mark_preview(&monitor)?.unwrap();
        assert!(preview.under.is_empty());
        assert_eq!(preview.over.len(), 2);
        let mut scratch = source.as_ref().clone();
        let (clean, overlays) = preview.prepare(&source, &mut scratch)?;
        let mut controls = Vec::new();
        state.paint_controls_cached(&mut scratch, screen, Some(&mut controls))?;
        let background = scratch.clone();
        let mut displayed = background.clone();

        for target in [
            Point { x: 110., y: 70. },
            Point { x: 20., y: 12. },
            Point { x: 160., y: 110. },
        ] {
            state.drag_mark(target);
            let preview = state.mark_preview(&monitor)?.unwrap();
            let regions = preview.regions();
            // Confirm diagonal segmented arrow bands genuinely overlap each other.
            let has_overlap = regions
                .iter()
                .enumerate()
                .any(|(i, a)| regions[i + 1..].iter().any(|b| boxes_intersect(a, b)));
            assert!(has_overlap, "expected overlapping dirty regions");
            preview.paint(&clean, &overlays, &mut scratch, &regions)?;
            state.paint_controls_cached(&mut scratch, screen, Some(&mut controls))?;
            displayed.pixels.copy_from_slice(&background.pixels);
            for area in &regions {
                for row in area.top..area.bottom {
                    let start = ((row * source.width + area.left) * 4) as usize;
                    let end = ((row * source.width + area.right) * 4) as usize;
                    let local = preview.offset(area.left, row);
                    displayed.pixels[start..end]
                        .copy_from_slice(&scratch.pixels[local..local + end - start]);
                }
            }
            let mut expected = source.as_ref().clone();
            let layer = state
                .editing
                .scene
                .render_scene(&source, None, None, Some(arrow_id))?;
            blit_opaque(&mut expected, &layer, 0, 0);
            state.paint_controls(&mut expected, screen)?;
            assert_eq!(displayed.pixels, expected.pixels);
        }
        Ok(())
    }

    #[test]
    fn non_top_mark_falls_back_for_backdrop_dependent_overlays_and_non_local_clips() -> Result<()> {
        let screen = ui_rect(0., 0., 360., 280.);
        for (name, overlay_kind) in [
            (
                "mosaic_pixel",
                MarkKind::Mosaic {
                    bounds: ui_rect(90., 60., 120., 100.),
                    mode: MosaicMode::Pixel,
                    strength: 12.,
                },
            ),
            (
                "mosaic_gaussian",
                MarkKind::Mosaic {
                    bounds: ui_rect(90., 60., 120., 100.),
                    mode: MosaicMode::Gaussian,
                    strength: 4.,
                },
            ),
            (
                "auto_mosaic",
                MarkKind::AutoMosaic {
                    regions: vec![ui_rect(90., 60., 120., 100.)],
                    mode: MosaicMode::Pixel,
                    strength: 10.,
                },
            ),
            (
                "eraser",
                MarkKind::Eraser {
                    points: vec![Point { x: 100., y: 80. }, Point { x: 180., y: 120. }],
                },
            ),
            (
                "magnifier",
                MarkKind::Magnifier {
                    center: Point { x: 240., y: 160. },
                    radius: 40.,
                    zoom: 2.,
                    source: Point { x: 120., y: 90. },
                },
            ),
            (
                "watermark",
                MarkKind::Watermark {
                    bounds: ui_rect(40., 40., 240., 160.),
                    text: "WM".into(),
                    angle: -0.2,
                    spacing: 24.,
                },
            ),
        ] {
            let mut state = test_state(screen);
            let source = Arc::get_mut(&mut state.monitors[0].1).unwrap();
            for (i, pixel) in source.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
                pixel.copy_from_slice(&[(i * 3) as u8, 120, 200, 255]);
            }
            state.selection = Some(ui_rect(20., 20., 300., 220.));
            state.enter_editing(screen);
            let bottom_id = state.editing.scene.add(
                MarkKind::Rectangle {
                    bounds: ui_rect(4., 4., 30., 24.),
                },
                MarkStyle {
                    argb: 0xffff0000,
                    fill: true,
                    ..Default::default()
                },
            );
            state.editing.scene.add(overlay_kind, MarkStyle::default());
            state.editing.scene.select(Point { x: 8., y: 8. }, 8.);
            assert_eq!(state.editing.scene.selected(), Some(bottom_id));
            state.editing.mark_drag = Some(MarkDrag::Move {
                last: Point { x: 8., y: 8. },
            });
            let monitor = state.monitors[0].0.clone();
            assert!(
                state.mark_preview(&monitor)?.is_none(),
                "expected full-frame fallback for overlay={name}"
            );

            // Verify moving the lower mark into the overlay's source region updates
            // the full-frame render identically to export.
            let clip = state.local_rect_selection(&monitor).unwrap();
            let crop = state.monitors[0].1.crop(clip)?;
            let before = Scene::render_opaque_scene(
                state.editing.scene.marks(),
                crop.clone(),
                None,
                None,
                Some(bottom_id),
            )?;
            state.drag_mark(Point { x: 140., y: 105. });
            let after = Scene::render_opaque_scene(
                state.editing.scene.marks(),
                crop.clone(),
                None,
                None,
                Some(bottom_id),
            )?;
            let expected = state
                .editing
                .scene
                .render_scene(&crop, None, None, Some(bottom_id))?;
            assert_eq!(after.pixels, expected.pixels, "overlay={name}");
            assert_ne!(after.pixels, before.pixels, "overlay={name}");
        }

        // Shaped selections and cross-monitor selections must remain on the full path.
        let mut state = test_state(screen);
        state.monitors.push((
            Monitor {
                handle: 2,
                bounds: ui_rect(360., 0., 360., 280.),
                dpi: 96,
                name: "Right".into(),
                hdr: false,
            },
            Arc::new(CapturedImage {
                width: 360,
                height: 280,
                pixels: vec![255; 360 * 280 * 4],
            }),
        ));
        state.selection = Some(ui_rect(20., 20., 300., 220.));
        state.enter_editing(screen);
        let bottom_id = state.editing.scene.add(
            MarkKind::Rectangle {
                bounds: ui_rect(20., 20., 80., 60.),
            },
            MarkStyle::default(),
        );
        state.editing.scene.add(
            MarkKind::Rectangle {
                bounds: ui_rect(60., 40., 80., 60.),
            },
            MarkStyle::default(),
        );
        state.editing.scene.select(Point { x: 20., y: 20. }, 8.);
        assert_eq!(state.editing.scene.selected(), Some(bottom_id));
        state.editing.mark_drag = Some(MarkDrag::Move {
            last: Point { x: 20., y: 20. },
        });
        let monitor = state.monitors[0].0.clone();
        assert!(state.mark_preview(&monitor)?.is_some());

        state.shape = SelectionShape::Rounded { radius: 16. };
        assert!(state.mark_preview(&monitor)?.is_none());
        state.shape = SelectionShape::Polygon(vec![
            Point { x: 20., y: 20. },
            Point { x: 320., y: 20. },
            Point { x: 170., y: 240. },
        ]);
        assert!(state.mark_preview(&monitor)?.is_none());
        state.shape = SelectionShape::Rectangle;
        state.selection = Some(ui_rect(200., 20., 300., 200.));
        assert!(state.mark_preview(&monitor)?.is_none());
        Ok(())
    }

    #[test]
    fn mosaic_toolbar_uses_independent_strengths_warm_white_style_and_shared_defaults() -> Result<()>
    {
        let monitor = ui_rect(0., 0., 1920., 1080.);
        let mut state = test_state(monitor);
        state.monitors[0].0.dpi = 144;
        let mark_cfg = orbment_core::config::VisionMarkConfig {
            mosaic: orbment_core::config::VisionMosaicConfig {
                mode: "Blur".into(),
                strength: 18.0,
            },
            ..Default::default()
        };
        state.configure_mark(&mark_cfg);
        assert_eq!(state.editing.mosaic.mode, MosaicMode::Gaussian);
        assert_eq!(state.editing.mosaic.blur_strength, 18.0);
        assert_eq!(state.editing.mosaic.pixel_strength, 16.0);

        state.selection = Some(ui_rect(240., 180., 680., 360.));
        state.enter_editing(monitor);
        let initial_stroke_width = state.editing.style.width;
        let mosaic_btn = center(state.tool_rect_for(ToolbarIcon::Mosaic).unwrap());
        assert!(state.press_control(mosaic_btn));
        assert_eq!(state.release_control(mosaic_btn), (true, None));
        assert_eq!(state.editing.tool, Some(ToolbarIcon::Mosaic));

        let layout = state.toolbar_layout().unwrap();
        assert!(layout.mosaic_controls);
        assert!(layout.mosaic_strength_rect.is_some());
        assert!(layout.properties.intersection(layout.bar).is_none());
        assert!(
            layout
                .properties
                .intersection(state.selection.unwrap())
                .is_none()
        );
        for &(index, rect) in &layout.style_items {
            assert_eq!(state.style_at(center(rect)), Some(index));
        }

        // Adjust Gaussian strength (+2) without altering brush width or Pixel strength.
        let plus = center(state.style_rect(layout.properties, 8));
        assert!(state.press_control(plus));
        assert_eq!(state.release_control(plus), (true, None));
        assert_eq!(state.editing.mosaic.blur_strength, 20.0);
        assert_eq!(state.editing.mosaic.pixel_strength, 16.0);
        assert_eq!(state.editing.style.width, initial_stroke_width);

        // Switch to Pixel (index 0), step strength (-4), then switch back to Gaussian (index 1).
        let pixel_btn = center(state.style_rect(layout.properties, 0));
        assert!(state.press_control(pixel_btn));
        assert_eq!(state.release_control(pixel_btn), (true, None));
        assert_eq!(state.editing.mosaic.mode, MosaicMode::Pixel);
        let minus = center(state.style_rect(layout.properties, 7));
        assert!(state.press_control(minus));
        assert_eq!(state.release_control(minus), (true, None));
        assert_eq!(state.editing.mosaic.pixel_strength, 12.0);
        assert_eq!(state.editing.mosaic.blur_strength, 20.0);
        assert_eq!(state.editing.style.width, initial_stroke_width);

        let blur_btn = center(state.style_rect(layout.properties, 1));
        assert!(state.press_control(blur_btn));
        assert_eq!(state.release_control(blur_btn), (true, None));
        assert_eq!(state.editing.mosaic.strength(), 20.0);

        // Switch to Sticker (index 6) and draw a mark, then clear tool and keep selection.
        let sticker_btn = center(state.style_rect(layout.properties, 6));
        assert!(state.press_control(sticker_btn));
        assert_eq!(state.release_control(sticker_btn), (true, None));
        let color_btn = center(state.style_rect(layout.properties, 10));
        assert!(state.press_control(color_btn));
        assert_eq!(state.release_control(color_btn), (true, None));
        state.editing.points = vec![Point { x: 20., y: 20. }, Point { x: 140., y: 100. }];
        state.commit_mark();
        state.editing.tool = None;
        let selected_layout = state.toolbar_layout().unwrap();
        assert!(selected_layout.mosaic_controls);
        let mark = state.editing.scene.selected_mark().unwrap();
        assert!(matches!(
            mark.kind,
            MarkKind::Mosaic {
                mode: MosaicMode::Sticker,
                ..
            }
        ));
        assert_eq!(mark.style.argb, COLORS[1]);

        // Editing selected opaque mosaic via controls is undoable.
        state.apply_style(2); // Solid
        assert!(matches!(
            state.editing.scene.selected_mark().unwrap().kind,
            MarkKind::Mosaic {
                mode: MosaicMode::Solid,
                ..
            }
        ));
        assert!(state.editing.scene.undo());
        assert!(matches!(
            state.editing.scene.marks()[0].kind,
            MarkKind::Mosaic {
                mode: MosaicMode::Sticker,
                ..
            }
        ));

        // Render mosaic properties panel with warm-white panel and selected-pill colors.
        let mut frame = CapturedImage {
            width: monitor.width as u32,
            height: monitor.height as u32,
            pixels: vec![0; (monitor.width * monitor.height) as usize * 4],
        };
        state.editing.tool = Some(ToolbarIcon::Mosaic);
        state.paint_controls(&mut frame, monitor)?;
        let expected_panel = CAPTURE_PANEL_BG.to_le_bytes();
        let expected_selected = CAPTURE_SELECTED_BG.to_le_bytes();
        assert!(
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[0..3] == expected_panel[0..3] && p[3] >= 245)
        );
        assert!(
            frame
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[0..3] == expected_selected[0..3] && p[3] >= 245)
        );
        Ok(())
    }

    #[test]
    fn incremental_preview_matches_export_for_all_mosaic_modes() -> Result<()> {
        let screen = ui_rect(0., 0., 480., 360.);
        let mut state = test_state(screen);
        let source = Arc::get_mut(&mut state.monitors[0].1).unwrap();
        for (i, pixel) in source.pixels.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            pixel.copy_from_slice(&[(i * 7) as u8, (i * 11 + 17) as u8, (i * 5 + 89) as u8, 255]);
        }
        state.selection = Some(ui_rect(40., 30., 360., 260.));
        state.enter_editing(screen);
        state.editing.tool = Some(ToolbarIcon::Mosaic);
        state.editing.style.argb = 0xff13c2c2;
        state.cursor = Point { x: -100., y: -100. };
        let (monitor, source) = (state.monitors[0].0.clone(), state.monitors[0].1.clone());

        for mode in MosaicMode::ALL {
            state.editing.mosaic.mode = mode;
            state.editing.points = vec![Point { x: 24., y: 20. }, Point { x: 210., y: 170. }];
            let preview = state.mark_preview(&monitor)?.unwrap();
            let mut scratch = source.as_ref().clone();
            let (clean, overlays) = preview.prepare(&source, &mut scratch)?;
            let mut controls = Vec::new();
            state.paint_controls_cached(&mut scratch, screen, Some(&mut controls))?;
            let background = scratch.clone();
            let regions = preview.regions();
            preview.paint(&clean, &overlays, &mut scratch, &regions)?;
            state.paint_controls_cached(&mut scratch, screen, Some(&mut controls))?;

            let mut displayed = background;
            for area in &regions {
                for row in area.top..area.bottom {
                    let start = ((row * source.width + area.left) * 4) as usize;
                    let end = ((row * source.width + area.right) * 4) as usize;
                    let local = preview.offset(area.left, row);
                    displayed.pixels[start..end]
                        .copy_from_slice(&scratch.pixels[local..local + end - start]);
                }
            }
            let mut expected = source.as_ref().clone();
            let (kind, style) = state.pending_mark().unwrap();
            let mark = state.editing.scene.pending_mark(kind, style);
            let layer = state.editing.scene.render_scene(
                &source.crop(preview.clip)?,
                None,
                Some(&mark),
                Some(mark.id),
            )?;
            blit_opaque(
                &mut expected,
                &layer,
                preview.clip.x as usize,
                preview.clip.y as usize,
            );
            state.paint_controls(&mut expected, screen)?;
            assert_eq!(displayed.pixels, expected.pixels, "mode={mode:?}");
        }
        Ok(())
    }

    #[test]
    fn privacy_mask_in_overlay_applies_independent_mosaics_guards_stale_and_keeps_capture_clean()
    -> Result<()> {
        let desktop = ui_rect(0., 0., 600., 400.);
        let mut state = test_state(desktop);
        // Selecting / passive / finished states ignore privacy requests.
        state.request_privacy();
        assert!(!state.privacy.is_in_flight());
        assert_eq!(state.privacy_notice(), None);

        state.selection = Some(ui_rect(40., 30., 300., 200.));
        state.enter_editing(desktop);
        let snapshot = state.current_privacy_snapshot().unwrap();
        let job_id = state
            .privacy
            .begin_synthetic(snapshot.clone(), (300, 200), Point::default())
            .unwrap();
        // Repeat request for unchanged selection is ignored.
        assert!(
            state
                .privacy
                .begin_synthetic(snapshot, (300, 200), Point::default())
                .is_none()
        );
        assert_eq!(state.privacy_notice(), Some(PrivacyNotice::Detecting));

        state.privacy.push_synthetic_result(
            job_id,
            Ok(vec![
                crate::PrivacyMaskRegion {
                    bounds: ui_rect(12., 18., 36., 36.),
                    avatar: true,
                },
                crate::PrivacyMaskRegion {
                    bounds: ui_rect(56., 22., 110., 20.),
                    avatar: false,
                },
            ]),
        );
        state.handle_privacy_ready();
        assert_eq!(state.privacy_notice(), Some(PrivacyNotice::TouchUp));
        assert_eq!(state.editing.scene.marks().len(), 2);
        assert!(matches!(
            state.editing.scene.marks()[0].kind,
            MarkKind::Mosaic {
                mode: MosaicMode::Sticker,
                ..
            }
        ));
        assert!(matches!(
            state.editing.scene.marks()[1].kind,
            MarkKind::Mosaic {
                mode: MosaicMode::Stripe,
                ..
            }
        ));

        // A display-only delete control is distinct from the top-right grip.
        let clean = state.selection_image(false)?.0;
        state.toggle_privacy();
        assert!(state.editing.scene.preview_unmasked());
        assert_ne!(state.selection_image(true)?.0.pixels, clean.pixels);
        assert_eq!(state.selection_image(false)?.0.pixels, clean.pixels);
        assert_eq!(state.privacy_notice(), Some(PrivacyNotice::Preview));
        state.toggle_privacy();
        assert!(!state.editing.scene.preview_unmasked());
        assert_eq!(state.selection_image(true)?.0.pixels, clean.pixels);
        assert_eq!(state.editing.tool, Some(ToolbarIcon::Privacy));
        assert!(state.begin_mark_drag(Point { x: 150., y: 62. }));
        state.commit_mark_drag();
        let close = state.mask_close().unwrap().0;
        assert!(state.mask_close_hit(Point {
            x: close.x + 40.,
            y: close.y + 30.
        }));
        assert!(!state.mask_close_hit(Point { x: 206., y: 52. }));
        let preview = state.selection_image(true)?.0;
        let i = 4 * ((close.y as usize + 2) * preview.width as usize + close.x as usize);
        assert_ne!(preview.pixels[i..i + 4], clean.pixels[i..i + 4]);
        assert_eq!(state.selection_image(false)?.0.pixels, clean.pixels);
        state.editing.scene.delete_selected();
        assert_eq!(state.editing.scene.marks().len(), 1);
        assert!(state.editing.scene.undo());
        // Individual move/delete and one-step batch undo both work.
        assert!(state.begin_mark_drag(Point { x: 60., y: 60. }));
        state.drag_mark(Point { x: 70., y: 65. });
        state.commit_mark_drag();
        assert_eq!(
            state.editing.scene.marks()[0].bounds(),
            ui_rect(22., 23., 36., 36.)
        );
        assert!(state.editing.scene.undo());
        assert_eq!(
            state.editing.scene.marks()[0].bounds(),
            ui_rect(12., 18., 36., 36.)
        );
        assert!(state.editing.scene.undo());
        assert!(state.editing.scene.marks().is_empty());

        // The next tap covers one target only; a manual drag is its own undo entry.
        state.privacy.touch.targets = vec![
            crate::PrivacyMaskRegion {
                bounds: ui_rect(12., 18., 36., 36.),
                avatar: true,
            },
            crate::PrivacyMaskRegion {
                bounds: ui_rect(56., 22., 110., 20.),
                avatar: false,
            },
        ];
        state.editing.points = vec![Point { x: 64., y: 31. }];
        state.commit_mark();
        assert_eq!(state.editing.scene.marks().len(), 1);
        assert_eq!(
            state.editing.scene.marks()[0].bounds(),
            ui_rect(56., 22., 110., 20.)
        );
        state.editing.points = vec![Point { x: 212., y: 100. }, Point { x: 185., y: 85. }];
        state.commit_mark();
        assert_eq!(state.editing.scene.marks().len(), 2);
        assert_eq!(
            state.editing.scene.marks()[1].bounds(),
            ui_rect(185., 85., 27., 15.)
        );
        assert!(state.editing.scene.undo() && state.editing.scene.undo());
        assert!(state.exit_touchup());
        // Manual mosaic drawing remains intact after privacy masking.
        state.editing.tool = Some(ToolbarIcon::Mosaic);
        state.editing.points = vec![Point { x: 10., y: 10. }, Point { x: 80., y: 40. }];
        state.commit_mark();
        assert_eq!(state.editing.scene.marks().len(), 1);

        // Moving selection or editing annotations invalidates an in-flight privacy result.
        let before_count = state.editing.scene.marks().len();
        let stale_snapshot = state.current_privacy_snapshot().unwrap();
        let stale_id = state
            .privacy
            .begin_synthetic(stale_snapshot, (300, 200), Point::default())
            .unwrap();
        state.selection = Some(ui_rect(60., 30., 300., 200.));
        assert_eq!(state.privacy_notice(), None);
        state.privacy.push_synthetic_result(
            stale_id,
            Ok(vec![crate::PrivacyMaskRegion {
                bounds: ui_rect(10., 10., 40., 40.),
                avatar: true,
            }]),
        );
        state.handle_privacy_ready();
        assert_eq!(state.editing.scene.marks().len(), before_count);

        // Empty and failure notices render onto the overlay frame without polluting capture pixels.
        let virtual_bounds = virtual_desktop();
        let monitor_rect = ui_rect(
            virtual_bounds.x,
            virtual_bounds.y,
            virtual_bounds.width.clamp(1., 600.),
            virtual_bounds.height.clamp(1., 400.),
        );
        let mut paint_state = test_state(monitor_rect);
        paint_state.selection = Some(monitor_rect);
        paint_state.enter_editing(monitor_rect);
        let empty_snap = paint_state.current_privacy_snapshot().unwrap();
        let empty_id = paint_state
            .privacy
            .begin_synthetic(
                empty_snap,
                (monitor_rect.width as u32, monitor_rect.height as u32),
                Point::default(),
            )
            .unwrap();
        paint_state
            .privacy
            .push_synthetic_result(empty_id, Ok(Vec::new()));
        paint_state.handle_privacy_ready();
        assert_eq!(paint_state.privacy_notice(), Some(PrivacyNotice::Empty));

        let mut frame = CapturedImage {
            width: monitor_rect.width as u32,
            height: monitor_rect.height as u32,
            pixels: vec![0; (monitor_rect.width * monitor_rect.height) as usize * 4],
        };
        paint_state.paint_controls(&mut frame, monitor_rect)?;
        if monitor_rect.width >= 260. && monitor_rect.height >= 80. {
            let (badge, _, _) =
                render_privacy_notice(PrivacyNotice::Empty, monitor_rect, 1.0)?.unwrap();
            assert!(badge.pixels.iter().any(|&channel| channel != 0));
            assert!(frame.pixels.iter().any(|&channel| channel != 0));
        }
        let (captured, _) = paint_state.selection_image(false)?;
        assert!(captured.pixels.iter().all(|&channel| channel == 17));

        // Cancelling clears privacy state safely.
        let cancel_snap = paint_state.current_privacy_snapshot().unwrap();
        let cancel_id = paint_state
            .privacy
            .begin_synthetic(
                cancel_snap,
                (monitor_rect.width as u32, monitor_rect.height as u32),
                Point::default(),
            )
            .unwrap();
        let _ = paint_state.cancel();
        paint_state
            .privacy
            .push_synthetic_result(cancel_id, Err(anyhow!("late failure")));
        paint_state.handle_privacy_ready();
        assert!(paint_state.editing.scene.marks().is_empty());
        assert_eq!(paint_state.privacy_notice(), None);
        Ok(())
    }

    #[test]
    fn collage_toolbar_works_in_primary_and_more_and_keeps_privacy_masks_rendered() -> Result<()> {
        let monitor = ui_rect(0., 0., 1280., 720.);
        let mut state = test_state(monitor);
        let source = Arc::get_mut(&mut state.monitors[0].1).unwrap();
        for chunk in source.pixels.as_chunks_mut::<4>().0 {
            chunk.copy_from_slice(&[20, 40, 220, 255]);
        }
        let selection = ui_rect(120., 80., 360., 240.);
        state.selection = Some(selection);
        state.enter_editing(monitor);

        // Default primary toolbar exposes Collage right after Pin.
        let layout = state.toolbar_layout().unwrap();
        let collage_pt = center(layout.tool_rect(ToolbarIcon::Collage).unwrap());
        assert!(state.press_control(collage_pt));
        assert_eq!(
            state.release_control(collage_pt),
            (true, Some(ToolbarIcon::Collage))
        );
        assert_eq!(ToolbarIcon::Collage.action(), Some(CaptureAction::Collage));

        // Moving Collage into More keeps it reachable and clickable.
        state.toolbar =
            CaptureToolbarConfig::from_config(&orbment_core::config::VisionCaptureToolbarConfig {
                primary: vec!["pin".into(), "save".into(), "copy".into(), "cancel".into()],
                more: vec!["collage".into(), "eraser".into()],
            });
        state.editing.more_open = true;
        let more_layout = state.toolbar_layout().unwrap();
        let more_pt = center(more_layout.tool_rect(ToolbarIcon::Collage).unwrap());
        assert!(state.press_control(more_pt));
        assert_eq!(
            state.release_control(more_pt),
            (true, Some(ToolbarIcon::Collage))
        );

        // Icon draws visible pixels.
        let mut icon_canvas = UiCanvas::new(32, 32)?;
        icon_canvas.icon(ToolbarIcon::Collage, 4., 4., CAPTURE_TEXT_PRIMARY);
        assert!(
            icon_canvas
                .image()
                .pixels
                .as_chunks::<4>()
                .0
                .iter()
                .any(|p| p[3] > 200)
        );

        // Finishing with CaptureAction::Collage exports rendered marks and keeps privacy
        // masks applied even when preview_unmasked is temporarily toggled on.
        state.editing.scene.add_privacy(
            MarkKind::Mosaic {
                bounds: ui_rect(10., 10., 40., 40.),
                mode: MosaicMode::Solid,
                strength: 12.,
            },
            MarkStyle {
                argb: 0xff112233,
                ..Default::default()
            },
        );
        assert!(state.editing.scene.toggle_privacy_preview());
        assert!(state.editing.scene.preview_unmasked());

        let (expected, _) = state.selection_image(false)?;
        state.finish(CaptureAction::Collage)?;
        assert!(state.finished);
        assert_eq!(state.events.len(), 1);
        let CaptureEvent::Selected {
            image,
            rect,
            action,
        } = &state.events[0]
        else {
            panic!("expected CaptureEvent::Selected");
        };
        assert_eq!(*action, CaptureAction::Collage);
        assert_eq!(*rect, selection);
        assert_eq!(image.pixels, expected.pixels);
        let masked_px = &image.pixels[(20 * image.width as usize + 20) * 4..][..4];
        assert_eq!(masked_px, &[0x33, 0x22, 0x11, 255]);
        Ok(())
    }
}
