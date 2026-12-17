//! Local animated / live desktop wallpapers (MP4 / GIF) rendered behind desktop icons.
//!
//! A background thread owns the rendering state and a `WS_POPUP` window that is re-parented
//! into Explorer's wallpaper `WorkerW` host (the window that sits behind `SHELLDLL_DefView`),
//! so desktop icons, clicks and every application stay above it. Videos are decoded with
//! Windows Media Foundation (H.264/HEVC/MP4 via the system codec graph) and GIFs with WIC.

use std::path::Path;
use std::sync::OnceLock;
use std::sync::mpsc::{self, Receiver, Sender, sync_channel};
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use windows::core::{BOOL, GUID, PCWSTR};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BI_RGB, BITMAPINFO, BITMAPINFOHEADER, BeginPaint, COLORONCOLOR, CreateSolidBrush, DIB_RGB_COLORS,
    DeleteObject, EndPaint, FillRect, GetMonitorInfoW, HDC, HGDIOBJ, InvalidateRect,
    MONITOR_DEFAULTTOPRIMARY, MONITORINFO, MonitorFromPoint, PAINTSTRUCT, SRCCOPY,
    SetStretchBltMode, StretchDIBits, UpdateWindow,
};
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICBitmapDecoder, IWICBitmapFrameDecode,
    IWICBitmapSource, IWICImagingFactory, WICBitmapDitherTypeNone, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnDemand,
};
use windows::Win32::Media::MediaFoundation::{
    IMFAttributes, IMFMediaType, IMFSourceReader, MFCreateAttributes, MFCreateMediaType,
    MFCreateSourceReaderFromURL, MFMediaType_Video, MFShutdown, MFStartup, MFVideoFormat_RGB32,
    MFSTARTUP_FULL, MF_MT_DEFAULT_STRIDE, MF_MT_FRAME_SIZE, MF_MT_MAJOR_TYPE, MF_MT_SUBTYPE,
    MF_SOURCE_READERF_ENDOFSTREAM, MF_SOURCE_READERF_ERROR, MF_SOURCE_READER_ALL_STREAMS,
    MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, MF_SOURCE_READER_FIRST_VIDEO_STREAM, MF_VERSION,
};
use windows::Win32::System::Com::StructuredStorage::{PROPVARIANT, PropVariantClear};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Variant::{VT_I2, VT_UI1, VT_UI2, VT_UI4};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, EnumWindows, FindWindowExW,
    FindWindowW, GWLP_USERDATA, GetClassNameW, GetClientRect, GetWindowLongPtrW, GetWindowRect,
    HTTRANSPARENT, HWND_TOP, IsWindowVisible, MSG, PM_REMOVE, PeekMessageW, PostQuitMessage,
    RegisterClassW, SMTO_NORMAL, SWP_NOACTIVATE, SWP_SHOWWINDOW, SendMessageTimeoutW, SetParent,
    SetWindowLongPtrW, SetWindowPos, TranslateMessage, WM_DESTROY, WM_ERASEBKGND, WM_NCHITTEST,
    WM_PAINT, WNDCLASSW, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_POPUP,
    WS_VISIBLE,
};
use windows::Win32::Foundation::HINSTANCE;

const VIDEO_EXTS: &[&str] = &["mp4", "m4v", "mov"];
const GIF_EXTS: &[&str] = &["gif"];
const WINDOW_CLASS: &str = "MacDeskLiveWallpaperWnd";

/// True when the file is a local video or animated GIF that the live wallpaper engine accepts.
pub fn is_supported_live_wallpaper(path: &str) -> bool {
    Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .is_some_and(|e| VIDEO_EXTS.contains(&e.as_str()) || GIF_EXTS.contains(&e.as_str()))
}

enum EngineMsg {
    Stop,
}

struct ActiveLive {
    path: String,
    tx: Sender<EngineMsg>,
    join: Option<JoinHandle<()>>,
}

static ACTIVE: OnceLock<std::sync::Mutex<Option<ActiveLive>>> = OnceLock::new();

fn active_slot() -> &'static std::sync::Mutex<Option<ActiveLive>> {
    ACTIVE.get_or_init(|| std::sync::Mutex::new(None))
}

/// Stops any live wallpaper that is currently playing and waits for its window to be torn down.
pub fn stop_live_wallpaper() {
    let taken = active_slot().lock().ok().and_then(|mut g| g.take());
    if let Some(mut active) = taken {
        let _ = active.tx.send(EngineMsg::Stop);
        if let Some(join) = active.join.take() {
            let _ = join.join();
        }
    }
}

/// Returns the file path of the live wallpaper currently playing, if any.
pub fn active_live_wallpaper() -> String {
    active_slot()
        .lock()
        .ok()
        .and_then(|g| g.as_ref().map(|a| a.path.clone()))
        .unwrap_or_default()
}

/// Replaces the current live wallpaper with `path`, blocking until the first frame is ready.
/// `fit` accepts `"cover"`, `"contain"` or `"fill"`. Returns `false` when the file cannot be
/// decoded or the desktop host window could not be created.
pub fn apply_live_wallpaper(path: &str, fit: &str) -> bool {
    if path.is_empty() || !Path::new(path).is_file() || !is_supported_live_wallpaper(path) {
        return false;
    }
    stop_live_wallpaper();

    let (tx, rx) = mpsc::channel::<EngineMsg>();
    let (ready_tx, ready_rx) = sync_channel::<Result<(), String>>(1);
    let path_owned = path.to_string();
    let fit_owned = fit.to_string();
    let thread_path = path_owned.clone();
    let join = thread::Builder::new()
        .name("macdesk-live-wallpaper".into())
        .spawn(move || {
            run_engine(thread_path, fit_owned, rx, ready_tx);
        });
    let Ok(join) = join else {
        return false;
    };
    let ok = ready_rx
        .recv_timeout(Duration::from_secs(8))
        .map(|r| r.is_ok())
        .unwrap_or(false);
    if ok {
        if let Ok(mut g) = active_slot().lock() {
            *g = Some(ActiveLive {
                path: path_owned,
                tx,
                join: Some(join),
            });
        }
        true
    } else {
        // Let the worker finish its own cleanup path if it is still alive.
        let _ = tx.send(EngineMsg::Stop);
        let _ = join.join();
        false
    }
}

// ---------------------------------------------------------------------------
// Desktop host + window
// ---------------------------------------------------------------------------

struct HostSearch {
    defview: Vec<u16>,
    workerw: Vec<u16>,
    found: HWND,
}

unsafe extern "system" fn enum_host_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
    unsafe {
        let ctx = &mut *(lparam.0 as *mut HostSearch);
        if !IsWindowVisible(hwnd).as_bool() {
            return BOOL(1);
        }
        if let Ok(defview) = FindWindowExW(
            Some(hwnd),
            None,
            PCWSTR(ctx.defview.as_ptr()),
            PCWSTR::null(),
        ) {
            if !defview.0.is_null() {
                // Classic layout: the WorkerW right behind the icon host is the wallpaper worker.
                if let Ok(worker) = FindWindowExW(
                    None,
                    Some(hwnd),
                    PCWSTR(ctx.workerw.as_ptr()),
                    PCWSTR::null(),
                ) {
                    if !worker.0.is_null() {
                        ctx.found = worker;
                        return BOOL(0);
                    }
                }
                let mut buf = [0u16; 32];
                let len = GetClassNameW(hwnd, &mut buf) as usize;
                if len == 7 && buf[..7].iter().zip(b"WorkerW".iter()).all(|(c, b)| *c == *b as u16) {
                    ctx.found = hwnd;
                    return BOOL(0);
                }
            }
        }
        BOOL(1)
    }
}

/// Finds the Explorer window that lives behind the desktop icons. `None` means Explorer has not
/// finished building its desktop hosts yet.
unsafe fn find_wallpaper_host() -> Option<HWND> {
    unsafe {
        let progman_cls = crate::util::to_wide("Progman");
        if let Ok(progman) = FindWindowW(PCWSTR(progman_cls.as_ptr()), PCWSTR::null()) {
            if !progman.0.is_null() {
                // Ask Progman to spawn a dedicated wallpaper WorkerW (no-op if it already exists).
                let _ = SendMessageTimeoutW(
                    progman,
                    0x052C,
                    WPARAM(0),
                    LPARAM(0),
                    SMTO_NORMAL,
                    1000,
                    None,
                );
            }
        }
        let mut ctx = HostSearch {
            defview: crate::util::to_wide("SHELLDLL_DefView"),
            workerw: crate::util::to_wide("WorkerW"),
            found: HWND::default(),
        };
        let _ = EnumWindows(
            Some(enum_host_proc),
            LPARAM(&mut ctx as *mut HostSearch as isize),
        );
        if !ctx.found.0.is_null() {
            return Some(ctx.found);
        }
        // Fallback for shells without a separate wallpaper WorkerW.
        FindWindowW(PCWSTR(progman_cls.as_ptr()), PCWSTR::null())
            .ok()
            .filter(|h| !h.0.is_null())
    }
}

unsafe fn primary_monitor_rect() -> RECT {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            mi.rcMonitor
        } else {
            RECT {
                left: 0,
                top: 0,
                right: 1280,
                bottom: 720,
            }
        }
    }
}

struct PaintState {
    frame: Vec<u8>,
    width: u32,
    height: u32,
    fit: FitMode,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FitMode {
    Cover,
    Contain,
    Fill,
}

impl FitMode {
    fn parse(s: &str) -> Self {
        match s.to_ascii_lowercase().as_str() {
            "contain" => FitMode::Contain,
            "fill" | "stretch" => FitMode::Fill,
            _ => FitMode::Cover,
        }
    }
}

unsafe extern "system" fn live_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        match msg {
            WM_ERASEBKGND => LRESULT(1),
            WM_NCHITTEST => LRESULT(HTTRANSPARENT as isize),
            WM_PAINT => {
                let mut ps = PAINTSTRUCT::default();
                let hdc = BeginPaint(hwnd, &mut ps);
                if !hdc.0.is_null() {
                    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const PaintState;
                    if !ptr.is_null() {
                        paint_frame(hdc, hwnd, &*ptr);
                    }
                }
                let _ = EndPaint(hwnd, &ps);
                LRESULT(0)
            }
            WM_DESTROY => {
                PostQuitMessage(0);
                LRESULT(0)
            }
            _ => DefWindowProcW(hwnd, msg, wparam, lparam),
        }
    }
}

unsafe fn paint_frame(hdc: HDC, hwnd: HWND, state: &PaintState) {
    unsafe {
        let mut client = RECT::default();
        if GetClientRect(hwnd, &mut client).is_err() {
            return;
        }
        let cw = (client.right - client.left).max(1);
        let ch = (client.bottom - client.top).max(1);
        // Black letterbox background
        let brush = CreateSolidBrush(windows::Win32::Foundation::COLORREF(0));
        let _ = FillRect(hdc, &client, brush);
        let _ = DeleteObject(HGDIOBJ(brush.0));
        if state.width == 0 || state.height == 0 || state.frame.is_empty() {
            return;
        }
        let fw = state.width as f32;
        let fh = state.height as f32;
        let (dx, dy, dw, dh) = match state.fit {
            FitMode::Fill => (0.0, 0.0, cw as f32, ch as f32),
            FitMode::Cover => {
                let scale = (cw as f32 / fw).max(ch as f32 / fh);
                let w = fw * scale;
                let h = fh * scale;
                ((cw as f32 - w) * 0.5, (ch as f32 - h) * 0.5, w, h)
            }
            FitMode::Contain => {
                let scale = (cw as f32 / fw).min(ch as f32 / fh);
                let w = fw * scale;
                let h = fh * scale;
                ((cw as f32 - w) * 0.5, (ch as f32 - h) * 0.5, w, h)
            }
        };
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: state.width as i32,
                biHeight: -(state.height as i32),
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                biSizeImage: (state.width * state.height * 4) as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let _ = SetStretchBltMode(hdc, COLORONCOLOR);
        let _ = StretchDIBits(
            hdc,
            dx.round() as i32,
            dy.round() as i32,
            dw.round().max(1.0) as i32,
            dh.round().max(1.0) as i32,
            0,
            0,
            state.width as i32,
            state.height as i32,
            Some(state.frame.as_ptr() as *const _),
            &bmi,
            DIB_RGB_COLORS,
            SRCCOPY,
        );
    }
}

unsafe fn create_wallpaper_window(paint: *mut PaintState, mon: RECT) -> Result<HWND, String> {
    unsafe {
        let width = (mon.right - mon.left).max(320);
        let height = (mon.bottom - mon.top).max(240);
        let class_w = crate::util::to_wide(WINDOW_CLASS);
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let wc = WNDCLASSW {
            lpfnWndProc: Some(live_wnd_proc),
            hInstance: hinst,
            lpszClassName: PCWSTR(class_w.as_ptr()),
            ..Default::default()
        };
        let _ = RegisterClassW(&wc);

        let host = find_wallpaper_host().ok_or_else(|| "找不到桌面壁纸宿主窗口".to_string())?;
        let hwnd = CreateWindowExW(
            WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW | WS_EX_TRANSPARENT,
            PCWSTR(class_w.as_ptr()),
            PCWSTR::null(),
            WS_POPUP | WS_VISIBLE,
            0,
            0,
            width,
            height,
            None,
            None,
            Some(hinst),
            None,
        )
        .map_err(|e| format!("创建动态壁纸窗口失败: {e}"))?;
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, paint as isize);

        // Reparent into the wallpaper WorkerW (behind desktop icons).
        let _ = SetParent(hwnd, Some(host));
        // After SetParent, coordinates are relative to the host's client area.
        let mut host_rect = RECT::default();
        let (mut x, mut y) = (0, 0);
        if GetWindowRect(host, &mut host_rect).is_ok() {
            x = mon.left - host_rect.left;
            y = mon.top - host_rect.top;
        }
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOP),
            x,
            y,
            width,
            height,
            SWP_NOACTIVATE | SWP_SHOWWINDOW,
        );
        Ok(hwnd)
    }
}

unsafe fn pump_messages() -> bool {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            if msg.message == windows::Win32::UI::WindowsAndMessaging::WM_QUIT {
                return false;
            }
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        true
    }
}

fn wait_until(deadline: Instant, rx: &Receiver<EngineMsg>) -> bool {
    loop {
        if rx.try_recv().is_ok() {
            return false;
        }
        if !unsafe { pump_messages() } {
            return false;
        }
        let now = Instant::now();
        if now >= deadline {
            return true;
        }
        thread::sleep((deadline - now).min(Duration::from_millis(8)));
    }
}

// ---------------------------------------------------------------------------
// Video decoding (Media Foundation)
// ---------------------------------------------------------------------------

struct VideoEngine {
    reader: IMFSourceReader,
    width: u32,
    height: u32,
    bottom_up: bool,
    reached_end: bool,
}

enum VideoStep {
    Frame { pixels: Vec<u8>, timestamp_100ns: i64 },
    EndOfStream,
    StreamGap,
}

impl VideoEngine {
    unsafe fn open(path: &str, max_w: u32, max_h: u32) -> Result<Self, String> {
        unsafe {
            let mut attrs: Option<IMFAttributes> = None;
            MFCreateAttributes(&mut attrs, 1).map_err(|e| format!("MF 属性初始化失败: {e}"))?;
            let attrs = attrs.ok_or_else(|| "MF 属性为空".to_string())?;
            attrs
                .SetUINT32(&MF_SOURCE_READER_ENABLE_VIDEO_PROCESSING, 1)
                .map_err(|e| format!("启用视频处理失败: {e}"))?;

            let wide = crate::util::to_wide(path);
            let reader = MFCreateSourceReaderFromURL(PCWSTR(wide.as_ptr()), &attrs)
                .map_err(|e| format!("无法打开视频文件: {e}"))?;
            let all = MF_SOURCE_READER_ALL_STREAMS.0 as u32;
            let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let _ = reader.SetStreamSelection(all, false);
            reader
                .SetStreamSelection(video, true)
                .map_err(|e| format!("启用视频流失败: {e}"))?;

            // Native frame size for fallback/output sizing.
            let mut src_w = 0u32;
            let mut src_h = 0u32;
            if let Ok(native) = reader.GetNativeMediaType(video, 0) {
                if let Ok(fs) = native.GetUINT64(&MF_MT_FRAME_SIZE) {
                    src_w = (fs >> 32) as u32;
                    src_h = (fs & 0xFFFF_FFFF) as u32;
                }
            }

            let (mut out_w, mut out_h) = (src_w.max(2), src_h.max(2));
            if src_w > 0 && src_h > 0 && max_w > 0 && max_h > 0 {
                let scale = (max_w as f32 / src_w as f32)
                    .min(max_h as f32 / src_h as f32)
                    .min(1.0);
                out_w = ((src_w as f32 * scale).round() as u32).max(2) & !1;
                out_h = ((src_h as f32 * scale).round() as u32).max(2) & !1;
            }

            let make_type = |with_size: bool| -> Result<IMFMediaType, String> {
                let mt = MFCreateMediaType().map_err(|e| format!("创建媒体类型失败: {e}"))?;
                mt.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)
                    .map_err(|e| e.to_string())?;
                mt.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)
                    .map_err(|e| e.to_string())?;
                if with_size {
                    let size = ((out_w as u64) << 32) | out_h as u64;
                    mt.SetUINT64(&MF_MT_FRAME_SIZE, size)
                        .map_err(|e| e.to_string())?;
                }
                Ok(mt)
            };

            let mut selected = false;
            for with_size in [true, false] {
                if let Ok(mt) = make_type(with_size) {
                    if reader.SetCurrentMediaType(video, None, &mt).is_ok() {
                        selected = true;
                        break;
                    }
                }
            }
            if !selected {
                return Err("系统缺少可用的视频解码器（MP4/H.264）".to_string());
            }

            let cur = reader
                .GetCurrentMediaType(video)
                .map_err(|e| format!("读取视频输出格式失败: {e}"))?;
            let fs = cur.GetUINT64(&MF_MT_FRAME_SIZE).unwrap_or(0);
            let mut width = (fs >> 32) as u32;
            let mut height = (fs & 0xFFFF_FFFF) as u32;
            if width == 0 || height == 0 {
                width = src_w.max(2);
                height = src_h.max(2);
            }
            let stride = cur
                .GetUINT32(&MF_MT_DEFAULT_STRIDE)
                .map(|v| v as i32)
                .unwrap_or(width as i32 * 4);
            // Media Foundation: positive stride = top-down, negative = bottom-up.
            let bottom_up = stride < 0;

            Ok(Self {
                reader,
                width,
                height,
                bottom_up,
                reached_end: false,
            })
        }
    }

    unsafe fn next(&mut self) -> Result<VideoStep, String> {
        unsafe {
            let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let mut flags = 0u32;
            let mut ts = 0i64;
            let mut sample: Option<windows::Win32::Media::MediaFoundation::IMFSample> = None;
            self.reader
                .ReadSample(video, 0, None, Some(&mut flags), Some(&mut ts), Some(&mut sample))
                .map_err(|e| format!("读取视频帧失败: {e}"))?;
            if flags & (MF_SOURCE_READERF_ERROR.0 as u32) != 0 {
                return Err("视频解码出错".to_string());
            }
            if flags & (MF_SOURCE_READERF_ENDOFSTREAM.0 as u32) != 0 {
                self.reached_end = true;
                return Ok(VideoStep::EndOfStream);
            }
            let Some(sample) = sample else {
                return Ok(VideoStep::StreamGap);
            };
            let count = sample.GetBufferCount().unwrap_or(0);
            if count == 0 {
                return Ok(VideoStep::StreamGap);
            }
            let buffer = sample
                .ConvertToContiguousBuffer()
                .map_err(|e| format!("视频缓冲转换失败: {e}"))?;
            let mut data_ptr: *mut u8 = std::ptr::null_mut();
            let mut cur_len = 0u32;
            buffer
                .Lock(&mut data_ptr, None, Some(&mut cur_len))
                .map_err(|e| format!("锁定视频缓冲失败: {e}"))?;
            let w = self.width as usize;
            let h = self.height as usize;
            let row = w * 4;
            let needed = row * h;
            let mut pixels = vec![0u8; needed];
            let src_len = cur_len as usize;
            if src_len >= needed && !data_ptr.is_null() {
                let src = std::slice::from_raw_parts(data_ptr, needed);
                if self.bottom_up {
                    for y in 0..h {
                        let src_row = &src[(h - 1 - y) * row..(h - y) * row];
                        let dst_row = &mut pixels[y * row..(y + 1) * row];
                        dst_row.copy_from_slice(src_row);
                    }
                } else {
                    pixels.copy_from_slice(src);
                }
            } else if !data_ptr.is_null() && src_len >= row * h.min(src_len / row.max(1)) {
                // Truncated buffer: copy what is available.
                let copy_len = src_len.min(needed);
                let src = std::slice::from_raw_parts(data_ptr, copy_len);
                pixels[..copy_len].copy_from_slice(src);
            }
            let _ = buffer.Unlock();
            for px in pixels.chunks_exact_mut(4) {
                px[3] = 255;
            }
            Ok(VideoStep::Frame {
                pixels,
                timestamp_100ns: ts,
            })
        }
    }

    unsafe fn rewind(&mut self) -> Result<(), String> {
        unsafe {
            let empty = PROPVARIANT::default();
            let guid_null = GUID::from_u128(0);
            self.reader
                .SetCurrentPosition(&guid_null, &empty)
                .map_err(|e| format!("视频回到开头失败: {e}"))?;
            let video = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
            let _ = self.reader.Flush(video);
            self.reached_end = false;
            Ok(())
        }
    }
}

impl Drop for VideoEngine {
    fn drop(&mut self) {
        // COM references are released as fields drop; the owner thread shuts MF down afterwards.
    }
}

// ---------------------------------------------------------------------------
// GIF decoding (WIC, multi-frame with disposal compositing)
// ---------------------------------------------------------------------------

fn gif_meta_u32(frame: &IWICBitmapFrameDecode, name: &str) -> Option<u32> {
    unsafe {
        let reader = frame.GetMetadataQueryReader().ok()?;
        let wide = crate::util::to_wide(name);
        let mut pv = PROPVARIANT::default();
        if reader
            .GetMetadataByName(PCWSTR(wide.as_ptr()), &mut pv)
            .is_err()
        {
            return None;
        }
        let vt = pv.Anonymous.Anonymous.vt;
        let val = if vt == VT_UI2 {
            pv.Anonymous.Anonymous.Anonymous.uiVal as u32
        } else if vt == VT_UI1 {
            pv.Anonymous.Anonymous.Anonymous.bVal as u32
        } else if vt == VT_I2 {
            pv.Anonymous.Anonymous.Anonymous.iVal.max(0) as u32
        } else if vt == VT_UI4 {
            pv.Anonymous.Anonymous.Anonymous.ulVal
        } else {
            0
        };
        let _ = PropVariantClear(&mut pv);
        Some(val)
    }
}

struct GifEngine {
    factory: IWICImagingFactory,
    decoder: IWICBitmapDecoder,
    count: u32,
    next_index: u32,
    width: u32,
    height: u32,
    canvas: Vec<u8>,
    prev_disposal: u8,
    saved_before_prev: Option<Vec<u8>>,
}

impl GifEngine {
    unsafe fn open(path: &str) -> Result<Self, String> {
        unsafe {
            let factory: IWICImagingFactory =
                CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER)
                    .map_err(|e| format!("WIC 初始化失败: {e}"))?;
            let wide = crate::util::to_wide(path);
            let decoder = factory
                .CreateDecoderFromFilename(
                    PCWSTR(wide.as_ptr()),
                    None,
                    windows::Win32::Foundation::GENERIC_READ,
                    WICDecodeMetadataCacheOnDemand,
                )
                .map_err(|e| format!("无法打开 GIF 文件: {e}"))?;
            let count = decoder
                .GetFrameCount()
                .map_err(|e| format!("读取 GIF 帧数失败: {e}"))?;
            if count == 0 {
                return Err("GIF 没有可播放的帧".to_string());
            }
            let frame0 = decoder
                .GetFrame(0)
                .map_err(|e| format!("读取 GIF 首帧失败: {e}"))?;
            let mut w = 0u32;
            let mut h = 0u32;
            frame0
                .GetSize(&mut w, &mut h)
                .map_err(|e| format!("读取 GIF 尺寸失败: {e}"))?;
            if w == 0 || h == 0 || w > 8192 || h > 8192 {
                return Err("GIF 尺寸不受支持".to_string());
            }
            let mut canvas = vec![0u8; (w as usize) * (h as usize) * 4];
            for px in canvas.chunks_exact_mut(4) {
                px[3] = 255;
            }
            Ok(Self {
                factory,
                decoder,
                count,
                next_index: 0,
                width: w,
                height: h,
                canvas,
                prev_disposal: 0,
                saved_before_prev: None,
            })
        }
    }

    unsafe fn next(&mut self) -> Result<(Vec<u8>, Duration), String> {
        unsafe {
            let idx = self.next_index;
            let frame = self
                .decoder
                .GetFrame(idx)
                .map_err(|e| format!("读取 GIF 第 {} 帧失败: {e}", idx + 1))?;
            let mut fw = 0u32;
            let mut fh = 0u32;
            frame
                .GetSize(&mut fw, &mut fh)
                .map_err(|e| format!("读取 GIF 帧尺寸失败: {e}"))?;
            let delay_cs = gif_meta_u32(&frame, "/grctlext/Delay").unwrap_or(10);
            let disposal = gif_meta_u32(&frame, "/grctlext/Disposal").unwrap_or(0) as u8;
            let left = gif_meta_u32(&frame, "/imgdesc/Left").unwrap_or(0);
            let top = gif_meta_u32(&frame, "/imgdesc/Top").unwrap_or(0);

            // Apply the previous frame's disposal method before drawing this frame.
            match self.prev_disposal {
                2 => {
                    for px in self.canvas.chunks_exact_mut(4) {
                        px[0] = 0;
                        px[1] = 0;
                        px[2] = 0;
                        px[3] = 255;
                    }
                }
                3 => {
                    if let Some(saved) = self.saved_before_prev.take() {
                        self.canvas = saved;
                    }
                }
                _ => {}
            }

            let saved_before = if disposal == 3 {
                Some(self.canvas.clone())
            } else {
                None
            };

            if fw > 0 && fh > 0 {
                let conv = self
                    .factory
                    .CreateFormatConverter()
                    .map_err(|e| format!("GIF 转换器创建失败: {e}"))?;
                let src: IWICBitmapSource = frame.clone().into();
                conv.Initialize(
                    &src,
                    &GUID_WICPixelFormat32bppPBGRA,
                    WICBitmapDitherTypeNone,
                    None,
                    0.0,
                    WICBitmapPaletteTypeCustom,
                )
                .map_err(|e| format!("GIF 帧格式转换失败: {e}"))?;
                let stride = fw * 4;
                let mut frame_pixels = vec![0u8; (stride * fh) as usize];
                conv.CopyPixels(std::ptr::null(), stride, &mut frame_pixels)
                    .map_err(|e| format!("GIF 帧解码失败: {e}"))?;
                // Composite source-over onto the persistent canvas.
                let cw = self.width as usize;
                let ch = self.height as usize;
                let ox = (left as usize).min(cw.saturating_sub(1));
                let oy = (top as usize).min(ch.saturating_sub(1));
                for y in 0..fh as usize {
                    let dy = oy + y;
                    if dy >= ch {
                        break;
                    }
                    for x in 0..fw as usize {
                        let dx = ox + x;
                        if dx >= cw {
                            break;
                        }
                        let si = (y * fw as usize + x) * 4;
                        let a = frame_pixels[si + 3] as u32;
                        if a == 0 {
                            continue;
                        }
                        let di = (dy * cw + dx) * 4;
                        if a >= 255 {
                            self.canvas[di..di + 4].copy_from_slice(&frame_pixels[si..si + 4]);
                        } else {
                            let inv = 255 - a;
                            // Source is premultiplied BGRA: dst = src + dst * (1 - a).
                            let b = (frame_pixels[si] as u32 + (self.canvas[di] as u32 * inv + 127) / 255).min(255);
                            let g = (frame_pixels[si + 1] as u32 + (self.canvas[di + 1] as u32 * inv + 127) / 255).min(255);
                            let r = (frame_pixels[si + 2] as u32 + (self.canvas[di + 2] as u32 * inv + 127) / 255).min(255);
                            self.canvas[di] = b as u8;
                            self.canvas[di + 1] = g as u8;
                            self.canvas[di + 2] = r as u8;
                            self.canvas[di + 3] = 255;
                        }
                    }
                }
            }

            self.prev_disposal = disposal;
            self.saved_before_prev = saved_before;
            self.next_index = (idx + 1) % self.count;
            let delay_ms = (delay_cs.max(2) as u64) * 10;
            Ok((self.canvas.clone(), Duration::from_millis(delay_ms.min(10_000))))
        }
    }
}

// ---------------------------------------------------------------------------
// Engine thread
// ---------------------------------------------------------------------------

enum Source {
    Video(VideoEngine),
    Gif(GifEngine),
}

fn run_engine(path: String, fit: String, rx: Receiver<EngineMsg>, ready: mpsc::SyncSender<Result<(), String>>) {
    unsafe {
        let co_ok = CoInitializeEx(None, COINIT_MULTITHREADED).is_ok();
        let is_gif = path.to_ascii_lowercase().ends_with(".gif");
        let mut mf_started = false;
        if !is_gif {
            if MFStartup(MF_VERSION, MFSTARTUP_FULL).is_err() {
                let _ = ready.send(Err("Media Foundation 启动失败".into()));
                return;
            }
            mf_started = true;
        }

        let mon = primary_monitor_rect();
        let mon_w = (mon.right - mon.left).max(320);
        let mon_h = (mon.bottom - mon.top).max(240);
        let max_w = 1920u32.min(mon_w as u32).max(640);
        let max_h = 1080u32.min(mon_h as u32).max(360);

        let mut source = match if is_gif {
            GifEngine::open(&path).map(Source::Gif)
        } else {
            VideoEngine::open(&path, max_w, max_h).map(Source::Video)
        } {
            Ok(s) => s,
            Err(err) => {
                let _ = ready.send(Err(err));
                if mf_started {
                    let _ = MFShutdown();
                }
                if co_ok {
                    CoUninitialize();
                }
                return;
            }
        };

        let (init_w, init_h) = match &source {
            Source::Video(v) => (v.width, v.height),
            Source::Gif(g) => (g.width, g.height),
        };
        let mut first_pixels = Vec::new();
        // Prime the first frame (also validates that decoding actually works).
        match &mut source {
            Source::Gif(g) => match g.next() {
                Ok((pixels, _)) => first_pixels = pixels,
                Err(err) => {
                    let _ = ready.send(Err(err));
                    return;
                }
            },
            Source::Video(v) => match v.next() {
                Ok(VideoStep::Frame { pixels, .. }) => first_pixels = pixels,
                Ok(_) => {}
                Err(err) => {
                    let _ = ready.send(Err(err));
                    if mf_started {
                        let _ = MFShutdown();
                    }
                    if co_ok {
                        CoUninitialize();
                    }
                    return;
                }
            },
        }

        let fit_mode = FitMode::parse(&fit);
        let mut paint = Box::new(PaintState {
            frame: Vec::new(),
            width: init_w,
            height: init_h,
            fit: fit_mode,
        });
        let paint_ptr: *mut PaintState = &mut *paint;
        let hwnd = match create_wallpaper_window(paint_ptr, mon) {
            Ok(h) => h,
            Err(err) => {
                let _ = ready.send(Err(err));
                if mf_started {
                    let _ = MFShutdown();
                }
                if co_ok {
                    CoUninitialize();
                }
                return;
            }
        };
        if !first_pixels.is_empty() {
            paint.width = init_w;
            paint.height = init_h;
            paint.frame = std::mem::take(&mut first_pixels);
            let _ = InvalidateRect(Some(hwnd), None, false);
            let _ = UpdateWindow(hwnd);
        }
        let _ = ready.send(Ok(()));

        // Main playback loop.
        let mut playback_start = Instant::now();
        let mut first_ts: Option<i64> = None;
        loop {
            if rx.try_recv().is_ok() || !pump_messages() {
                break;
            }
            match &mut source {
                Source::Video(video) => {
                    if video.reached_end {
                        if video.rewind().is_err() {
                            break;
                        }
                        first_ts = None;
                        playback_start = Instant::now();
                        continue;
                    }
                    match video.next() {
                        Ok(VideoStep::EndOfStream) => {
                            if video.rewind().is_err() {
                                break;
                            }
                            first_ts = None;
                            playback_start = Instant::now();
                        }
                        Ok(VideoStep::StreamGap) => {
                            if !wait_until(Instant::now() + Duration::from_millis(9), &rx) {
                                break;
                            }
                        }
                        Ok(VideoStep::Frame {
                            pixels,
                            timestamp_100ns,
                        }) => {
                            if first_ts.is_none() {
                                first_ts = Some(timestamp_100ns);
                                playback_start = Instant::now();
                            }
                            let t0 = first_ts.unwrap_or(timestamp_100ns);
                            let rel_ns = (timestamp_100ns - t0).max(0) as u64 * 100;
                            // Guard against absurd timestamps (broken files) - cap at 1 hour.
                            let rel = Duration::from_nanos(rel_ns.min(3_600_000_000_000));
                            let deadline = playback_start + rel;
                            if !wait_until(deadline, &rx) {
                                break;
                            }
                            paint.frame = pixels;
                            let _ = InvalidateRect(Some(hwnd), None, false);
                            let _ = UpdateWindow(hwnd);
                            if !pump_messages() {
                                break;
                            }
                        }
                        Err(_) => {
                            // Decode error: wait a beat and offer a chance to stop.
                            if !wait_until(Instant::now() + Duration::from_millis(250), &rx) {
                                break;
                            }
                        }
                    }
                }
                Source::Gif(gif) => {
                    match gif.next() {
                        Ok((pixels, delay)) => {
                            paint.frame = pixels;
                            let _ = InvalidateRect(Some(hwnd), None, false);
                            let _ = UpdateWindow(hwnd);
                            if !wait_until(Instant::now() + delay, &rx) {
                                break;
                            }
                        }
                        Err(_) => {
                            if !wait_until(Instant::now() + Duration::from_millis(250), &rx) {
                                break;
                            }
                        }
                    }
                }
            }
        }

        // Teardown on the engine thread.
        let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
        let _ = DestroyWindow(hwnd);
        let _ = pump_messages();
        drop(paint);
        drop(source);
        if mf_started {
            let _ = MFShutdown();
        }
        if co_ok {
            CoUninitialize();
        }
    }
}