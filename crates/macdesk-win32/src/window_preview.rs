//! Last-frame previews for minimized windows (used by the Dock hover preview).
//!
//! DWM thumbnails cannot be bound to an iconic source window, so instead we keep
//! a small downscaled snapshot of the window while it is still visible on screen.
//! If no snapshot was taken before the window vanished, `capture_window_print`
//! asks the window to paint itself into an offscreen bitmap as a fallback.

use crate::icons::IconBitmap;
use crate::util::hwnd_from_isize;
use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GdiFlush, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HDC, ROP_CODE, SRCCOPY,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetSystemMetrics, GetWindowPlacement, GetWindowRect, IsHungAppWindow, IsIconic, IsWindow,
    IsWindowVisible, PW_RENDERFULLCONTENT, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, WINDOWPLACEMENT,
};

/// Longest edge keeps thumbnails crisp at high DPI without wasting VRAM.
pub const PREVIEW_MAX_WIDTH: u32 = 480;
pub const PREVIEW_MAX_HEIGHT: u32 = 320;
const CAPTUREBLT: u32 = 0x4000_0000;

struct Dib {
    dc: HDC,
    bitmap: windows::Win32::Graphics::Gdi::HBITMAP,
    old: windows::Win32::Graphics::Gdi::HGDIOBJ,
    bits: *mut c_void,
    width: i32,
    height: i32,
}

impl Dib {
    unsafe fn new(mem: HDC, width: i32, height: i32) -> Option<Self> {
        if width <= 0 || height <= 0 || width > 16384 || height > 16384 {
            return None;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: width,
                biHeight: -height,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0 as u32,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut c_void = std::ptr::null_mut();
        unsafe {
            let bitmap = CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0).ok()?;
            if bits.is_null() {
                let _ = DeleteObject(bitmap.into());
                return None;
            }
            let old = SelectObject(mem, bitmap.into());
            if old.is_invalid() {
                let _ = DeleteObject(bitmap.into());
                return None;
            }
            Some(Self { dc: mem, bitmap, old, bits, width, height })
        }
    }

    // Complete queued GDI writes before borrowing the selected bitmap.
    fn pixels(&self) -> Option<&[u8]> {
        if !unsafe { GdiFlush() }.as_bool() {
            return None;
        }
        let len = self.width as usize * self.height as usize * 4;
        Some(unsafe { std::slice::from_raw_parts(self.bits as *const u8, len) })
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _bitmap_deleted = DeleteObject(self.bitmap.into());
            let _dc_deleted = DeleteDC(self.dc);
            #[cfg(test)]
            {
                assert!(_bitmap_deleted.as_bool());
                assert!(_dc_deleted.as_bool());
            }
        }
    }
}

fn scaled_size(width: u32, height: u32) -> Option<(u32, u32)> {
    fit_pixels(width, height, (PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT))
}

fn fit_pixels(width: u32, height: u32, bounds: (u32, u32)) -> Option<(u32, u32)> {
    if width == 0 || height == 0 || bounds.0 == 0 || bounds.1 == 0 {
        return None;
    }
    let scale = (bounds.0 as f32 / width as f32)
        .min(bounds.1 as f32 / height as f32)
        .min(1.0);
    Some(((width as f32 * scale).round().max(1.0) as u32, (height as f32 * scale).round().max(1.0) as u32))
}

// Precompute horizontal samples once per frame. 12 fractional bits per axis
// keep a weighted 8-bit channel plus rounding within u32.
fn opaque_bilinear(src: &[u8], sw: u32, sh: u32, stride: usize, dw: u32, dh: u32) -> Vec<u8> {
    const ONE: u32 = 4096;
    let axis = |i: u32, from: u32, to: u32| {
        let pos = ((i as f64 + 0.5) * from as f64 / to as f64 - 0.5)
            .clamp(0.0, (from - 1) as f64);
        let lo = pos as usize;
        (lo, (lo + 1).min(from as usize - 1), ((pos - lo as f64) * ONE as f64).round() as u32)
    };
    let mut out = vec![255; dw as usize * dh as usize * 4];
    if sw == 0 || sh == 0 || dw == 0 || dh == 0 {
        return out;
    }
    let xs: Vec<_> = (0..dw).map(|x| axis(x, sw, dw)).collect();
    for (y, row) in out.chunks_exact_mut(dw as usize * 4).enumerate() {
        let (y0, y1, ty) = axis(y as u32, sh, dh);
        let top = &src[y0 * stride..][..sw as usize * 4];
        let bottom = &src[y1 * stride..][..sw as usize * 4];
        for (pixel, &(x0, x1, tx)) in row.chunks_exact_mut(4).zip(&xs) {
            for c in 0..3 {
                let l = x0 * 4 + c;
                let r = x1 * 4 + c;
                let a = top[l] as u32 * (ONE - tx) + top[r] as u32 * tx;
                let b = bottom[l] as u32 * (ONE - tx) + bottom[r] as u32 * tx;
                pixel[c] = ((a * (ONE - ty) + b * ty + (1 << 23)) >> 24) as u8;
            }
        }
    }
    out
}

fn make_bitmap(pixels: &[u8], width: u32, height: u32) -> Option<IconBitmap> {
    make_strided_bitmap(pixels, width, height, width as usize * 4)
}

// Read the cropped DIB by stride. A 4K fallback used to allocate another
// full 31.6 MiB BGRA buffer before shrinking it to thumbnail size.
fn make_strided_bitmap(pixels: &[u8], width: u32, height: u32, stride: usize) -> Option<IconBitmap> {
    convert_frame(pixels, width, height, stride, scaled_size(width, height)?)
}

fn convert_frame(pixels: &[u8], width: u32, height: u32, stride: usize, (dw, dh): (u32, u32)) -> Option<IconBitmap> {
    let row_bytes = width as usize * 4;
    if stride < row_bytes || height == 0 || width == 0
        || (height as usize - 1).checked_mul(stride)?.checked_add(row_bytes)? > pixels.len()
    {
        return None;
    }
    let out = if dw != width || dh != height {
        opaque_bilinear(pixels, width, height, stride, dw, dh)
    } else {
        let mut out = Vec::with_capacity(row_bytes * height as usize);
        for row in pixels.chunks(stride).take(height as usize) {
            out.extend_from_slice(&row[..row_bytes]);
        }
        for p in out.chunks_exact_mut(4) {
            p[3] = 255;
        }
        out
    };
    if out.chunks_exact(4).all(|p| p[0] == 0 && p[1] == 0 && p[2] == 0)
        || looks_like_unpainted_body(&out, dw, dh)
    {
        // A completely empty frame is useless as a preview.
        return None;
    }
    Some(IconBitmap { width: dw, height: dh, pixels: out })
}

/// Fraction of pixels that are (almost) pure black. A minimized Qt/Chromium window asked to
/// paint through PrintWindow returns an otherwise black surface with only a title strip, so
/// such a frame must be rejected instead of cached and shown as the hover preview.
fn near_black_ratio(pixels: &[u8]) -> f32 {
    let total = pixels.len() / 4;
    if total == 0 {
        return 1.0;
    }
    let dark = pixels
        .chunks_exact(4)
        .filter(|p| p[0] <= 8 && p[1] <= 8 && p[2] <= 8)
        .count();
    dark as f32 / total as f32
}

/// A minimized Chromium/Electron window can still paint its tab/title strip while leaving
/// the body as a solid blank bitmap. Reject that stub so it never becomes a cached preview.
fn looks_like_unpainted_body(pixels: &[u8], width: u32, height: u32) -> bool {
    if width < 100 || height < 100 {
        return false;
    }
    // Ignore the top 20% (tab strip / toolbar) and inspect the document body.
    let first_row = ((height * 20) / 100).min(height - 1) as usize;
    let body = &pixels[first_row * width as usize * 4..];
    let total = body.len() / 4;
    if total == 0 {
        return true;
    }
    let blank = body
        .chunks_exact(4)
        .filter(|p| {
            (p[0] <= 8 && p[1] <= 8 && p[2] <= 8)
                || (p[0] >= 247 && p[1] >= 247 && p[2] >= 247)
        })
        .count();
    blank.saturating_mul(1000) >= total.saturating_mul(998)
}

/// Last input in this session. The two 32-bit tick values wrap together.
pub fn session_input_idle_ms() -> u32 {
    use windows::Win32::System::SystemInformation::GetTickCount;
    use windows::Win32::UI::Input::KeyboardAndMouse::{GetLastInputInfo, LASTINPUTINFO};
    let mut info = LASTINPUTINFO { cbSize: size_of::<LASTINPUTINFO>() as u32, ..Default::default() };
    unsafe {
        if GetLastInputInfo(&mut info).as_bool() {
            GetTickCount().wrapping_sub(info.dwTime)
        } else {
            0
        }
    }
}

/// Captures what is currently visible on the desktop for `hwnd` (ignored while minimized).
pub fn capture_window_snapshot(hwnd_id: isize) -> Option<IconBitmap> {
    capture_snapshot_timed(hwnd_id, &mut 0)
}

/// Return only the CPU conversion time separately. Reading pixels flushes GDI first.
pub fn capture_snapshot_timed(hwnd_id: isize, conversion_us: &mut u64) -> Option<IconBitmap> {
    *conversion_us = 0;
    if hwnd_id == 0 {
        return None;
    }
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if hwnd.0.is_null() || !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return None;
        }
        // A delayed focus/move event can now point at a covered window.
        if GetForegroundWindow() != hwnd {
            return None;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, size_of::<u32>() as u32).is_ok() && cloaked != 0 {
            return None;
        }
        let mut bounds = RECT::default();
        if DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut bounds as *mut RECT as *mut c_void, size_of::<RECT>() as u32).is_err() {
            if GetWindowRect(hwnd, &mut bounds).is_err() {
                return None;
            }
        }
        let vx = GetSystemMetrics(SM_XVIRTUALSCREEN);
        let vy = GetSystemMetrics(SM_YVIRTUALSCREEN);
        let vw = GetSystemMetrics(SM_CXVIRTUALSCREEN);
        let vh = GetSystemMetrics(SM_CYVIRTUALSCREEN);
        let left = bounds.left.max(vx);
        let top = bounds.top.max(vy);
        let right = bounds.right.min(vx + vw);
        let bottom = bounds.bottom.min(vy + vh);
        let width = right - left;
        let height = bottom - top;
        if width < 16 || height < 16 {
            return None;
        }
        let screen = GetDC(None);
        if screen.is_invalid() {
            return None;
        }
        let mem = CreateCompatibleDC(Some(screen));
        if mem.is_invalid() {
            ReleaseDC(None, screen);
            return None;
        }
        let dib = match Dib::new(mem, width, height) {
            Some(d) => d,
            None => {
                let _ = DeleteDC(mem);
                ReleaseDC(None, screen);
                return None;
            }
        };
        // A screen DC is origin-anchored at the primary monitor; virtual-desktop
        // coordinates (negative on monitors left/above the primary) go straight in.
        let copied = BitBlt(dib.dc, 0, 0, width, height, Some(screen), left, top, SRCCOPY | ROP_CODE(CAPTUREBLT)).is_ok();
        ReleaseDC(None, screen);
        if !copied || GetForegroundWindow() != hwnd || IsIconic(hwnd).as_bool() {
            return None;
        }
        let pixels = dib.pixels()?;
        let start = std::time::Instant::now();
        let result = make_bitmap(pixels, width as u32, height as u32);
        *conversion_us = start.elapsed().as_micros() as u64;
        result
    }
}

/// Captures the full offscreen frame of a window that is currently visible (not minimized,
/// not cloaked). Uses PrintWindow so another window covering it does not corrupt the result.
/// Returns `None` for minimized/hidden windows and for frames that are mostly black.
pub fn capture_visible_window_print(hwnd_id: isize) -> Option<IconBitmap> {
    if hwnd_id == 0 {
        return None;
    }
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if hwnd.0.is_null() || !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return None;
        }
        if IsIconic(hwnd).as_bool() {
            return None;
        }
        // PrintWindow waits for the target thread to paint; never let a hung client stall the
        // event hub that also handles window tracking and Dock previews.
        if IsHungAppWindow(hwnd).as_bool() {
            return None;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(hwnd, DWMWA_CLOAKED, &mut cloaked as *mut u32 as *mut c_void, size_of::<u32>() as u32).is_ok() && cloaked != 0 {
            return None;
        }
    }
    capture_window_print(hwnd_id)
}

/// Asks a window (including a minimized one) to paint itself into an offscreen bitmap.
/// Returns `None` when the app rejects the request or only produces an empty frame.
pub fn capture_window_print(hwnd_id: isize) -> Option<IconBitmap> {
    capture_window_print_fit(hwnd_id, (PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT))
}

/// Capture into a bounded physical viewport without changing the source window.
pub fn capture_window_print_fit(hwnd_id: isize, bounds: (u32, u32)) -> Option<IconBitmap> {
    if hwnd_id == 0 {
        return None;
    }
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if hwnd.0.is_null() || !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        let mut wr = RECT::default();
        if GetWindowRect(hwnd, &mut wr).is_err() {
            return None;
        }
        let mut width = wr.right - wr.left;
        let mut height = wr.bottom - wr.top;
        // A minimized window reports its 158x26 iconic thumbnail rect from GetWindowRect,
        // which is large enough to pass the sanity check below while containing only the
        // title bar. Always use the restored placement for iconic windows.
        if IsIconic(hwnd).as_bool() || width < 16 || height < 16 || width > 8192 || height > 8192 {
            let mut placement = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
            if GetWindowPlacement(hwnd, &mut placement).is_ok() {
                let nw = placement.rcNormalPosition.right - placement.rcNormalPosition.left;
                let nh = placement.rcNormalPosition.bottom - placement.rcNormalPosition.top;
                if nw >= 16 && nh >= 16 {
                    width = nw;
                    height = nh;
                }
            }
        }
        if width < 16 || height < 16 || width > 8192 || height > 8192 {
            return None;
        }
        let mem = CreateCompatibleDC(None);
        if mem.is_invalid() {
            return None;
        }
        let dib = match Dib::new(mem, width, height) {
            Some(d) => d,
            None => {
                let _ = DeleteDC(mem);
                return None;
            }
        };
        let mut ok = PrintWindow(hwnd, dib.dc, PRINT_WINDOW_FLAGS(PW_RENDERFULLCONTENT)).as_bool();
        if !ok {
            ok = PrintWindow(hwnd, dib.dc, PRINT_WINDOW_FLAGS(0)).as_bool();
        }
        if !ok { return None; }

        // Trim the invisible DWM resize borders when their geometry is sane.
        let raw = dib.pixels()?;
        let mut er = RECT::default();
        let (mut crop_x, mut crop_y, mut crop_w, mut crop_h) = (0, 0, width, height);
        if DwmGetWindowAttribute(hwnd, DWMWA_EXTENDED_FRAME_BOUNDS, &mut er as *mut RECT as *mut c_void, size_of::<RECT>() as u32).is_ok() {
            let il = er.left - wr.left;
            let it = er.top - wr.top;
            let ir = wr.right - er.right;
            let ib = wr.bottom - er.bottom;
            let rw = er.right - er.left;
            let rh = er.bottom - er.top;
            if il >= 0 && it >= 0 && ir > 0 && ib > 0 && rw >= 16 && rh >= 16 && rw <= width && rh <= height {
                crop_x = il;
                crop_y = it;
                crop_w = rw;
                crop_h = rh;
            }
        }
        if crop_x < 0 || crop_y < 0 || crop_x + crop_w > width || crop_y + crop_h > height {
            return None;
        }
        let offset = (crop_y as usize * width as usize + crop_x as usize) * 4;
        let frame = convert_frame(
            raw.get(offset..)?, crop_w as u32, crop_h as u32, width as usize * 4,
            fit_pixels(crop_w as u32, crop_h as u32, bounds)?,
        )?;
        (near_black_ratio(&frame.pixels) <= 0.95).then_some(frame)
    }
}

/// Explicit Stage Wall live preview. The target keeps its own size, and DWM
/// supplies live frames. Only the cockpit can request a temporary restore.
pub struct StageLivePreview {
    pub hwnd: isize,
    pub pid: u32,
    control: Arc<LeaseControl>,
    shared: Arc<SupervisorShared>,
}

/// Converts a desired visible-frame width and aspect into an outer window size. `insets` are
/// the DWM invisible resize borders `(left, top, right, bottom)`; DWM thumbnails show only the
/// frame inside them, so sizing the outer window to the card aspect would leave black bars.
fn reflow_outer_size(
    desired_width: i32,
    aspect: f32,
    insets: (i32, i32, i32, i32),
    available: (i32, i32),
) -> Option<(i32, i32)> {
    if !aspect.is_finite() || !(0.35..=5.0).contains(&aspect) {
        return None;
    }
    let (left, top, right, bottom) = insets;
    let extra_w = left.max(0) + right.max(0);
    let extra_h = top.max(0) + bottom.max(0);
    let mut visible_w = (desired_width - extra_w).max(320).clamp(640, 2600);
    let mut visible_h = ((visible_w as f32) / aspect).round() as i32;
    if visible_h > 2400 {
        visible_h = 2400;
        visible_w = ((visible_h as f32) * aspect).round() as i32;
    } else if visible_h < 320 {
        visible_h = 320;
        visible_w = ((visible_h as f32) * aspect).round() as i32;
    }
    // Do not spill a temporary source onto an uncovered adjacent monitor.
    let max_w = available.0.saturating_sub(extra_w);
    let max_h = available.1.saturating_sub(extra_h);
    if max_w < 160 || max_h < 120 { return None; }
    if visible_w > max_w || visible_h > max_h {
        visible_w = visible_w.min(max_w).min((max_h as f32 * aspect).floor() as i32);
        visible_h = (visible_w as f32 / aspect).round() as i32;
    }
    (visible_w >= 160 && visible_h >= 120 && visible_h <= max_h)
        .then_some((visible_w + extra_w, visible_h + extra_h))
}

static ACTIVE: std::sync::LazyLock<std::sync::Mutex<std::collections::HashSet<isize>>> =
    std::sync::LazyLock::new(Default::default);

const LEASE_ACTIVE: u8 = 0;
const LEASE_CANCEL_RESTORE: u8 = 1;
const LEASE_TAKEOVER: u8 = 2;
const LEASE_MONITOR_INTERVAL: Duration = Duration::from_millis(100);

struct LeaseControl {
    hwnd: isize,
    finished: AtomicBool,
    /// 0 running, 1 dropped (restore when still unchanged), 2 taken over (never restore).
    stop: AtomicU8,
}

impl LeaseControl {
    fn stop_reason(&self) -> u8 {
        self.stop.load(Ordering::Acquire)
    }
}

struct MonitoringState {
    original_placement: WINDOWPLACEMENT,
    rect: RECT,
    expected_restore: macdesk_core::dock_metrics::ScreenRect,
}

enum LeasePhase {
    Starting,
    Monitoring(MonitoringState),
}

struct LeaseTask {
    hwnd: isize,
    pid: u32,
    cover: isize,
    auto: bool,
    resize_aspect: Option<f32>,
    control: Arc<LeaseControl>,
    phase: LeasePhase,
    next_check: std::time::Instant,
}

struct SupervisorState {
    /// Bumped under the mutex by every enqueue/cancel so the worker cannot miss a
    /// notification that arrives between draining its task list and waiting.
    wake_epoch: u64,
    tasks: Vec<LeaseTask>,
}

struct SupervisorShared {
    state: Mutex<SupervisorState>,
    wake: Condvar,
}

struct SupervisorHandle {
    shared: Arc<SupervisorShared>,
}

/// One process-wide worker owns every temporary-restore lease. Per-lease state is
/// driven from this loop; handles only signal cancel/takeover through atomics.
static SUPERVISOR: std::sync::LazyLock<Option<SupervisorHandle>> =
    std::sync::LazyLock::new(SupervisorHandle::start);

impl SupervisorHandle {
    fn start() -> Option<Self> {
        let shared = Arc::new(SupervisorShared {
            state: Mutex::new(SupervisorState { wake_epoch: 0, tasks: Vec::new() }),
            wake: Condvar::new(),
        });
        let worker = shared.clone();
        std::thread::Builder::new()
            .name("macdesk-stage-live".into())
            .spawn(move || run_supervisor(worker))
            .ok()?;
        Some(Self { shared })
    }

    fn enqueue(&self, task: LeaseTask) {
        let mut state = self.shared.state.lock().unwrap_or_else(|e| e.into_inner());
        state.tasks.push(task);
        state.wake_epoch = state.wake_epoch.wrapping_add(1);
        drop(state);
        self.shared.wake.notify_all();
    }
}

fn signal_lease(shared: &SupervisorShared, control: &LeaseControl, stop: u8) {
    let _ = control.stop.compare_exchange(
        LEASE_ACTIVE,
        stop,
        Ordering::AcqRel,
        Ordering::Acquire,
    );
    let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
    state.wake_epoch = state.wake_epoch.wrapping_add(1);
    drop(state);
    shared.wake.notify_all();
}

fn finish_lease(control: &LeaseControl) {
    if let Ok(mut active) = ACTIVE.lock() {
        active.remove(&control.hwnd);
    }
    control.finished.store(true, Ordering::Release);
}

fn run_supervisor(shared: Arc<SupervisorShared>) {
    let mut local: Vec<LeaseTask> = Vec::new();
    loop {
        let epoch = {
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            let epoch = state.wake_epoch;
            local.append(&mut state.tasks);
            epoch
        };

        if !local.is_empty() {
            let mut remaining = Vec::with_capacity(local.len());
            let mut parallel_releases: Vec<LeaseTask> = Vec::new();
            let now = std::time::Instant::now();
            for mut task in local.drain(..) {
                if task.control.finished.load(Ordering::Acquire) {
                    continue;
                }
                let stop = task.control.stop_reason();
                match task.phase {
                    LeasePhase::Starting => {
                        if stop != LEASE_ACTIVE {
                            finish_lease(&task.control);
                            continue;
                        }
                        match begin_lease(&task) {
                            Some(monitor) => {
                                task.phase = LeasePhase::Monitoring(monitor);
                                task.next_check = std::time::Instant::now() + LEASE_MONITOR_INTERVAL;
                                remaining.push(task);
                            }
                            None => finish_lease(&task.control),
                        }
                    }
                    LeasePhase::Monitoring(_)
                        if stop != LEASE_ACTIVE || now >= task.next_check =>
                    {
                        let LeasePhase::Monitoring(monitor) =
                            std::mem::replace(&mut task.phase, LeasePhase::Starting)
                        else {
                            continue;
                        };
                        if stop == LEASE_TAKEOVER {
                            finish_lease(&task.control);
                        } else if stop == LEASE_CANCEL_RESTORE {
                            task.phase = LeasePhase::Monitoring(monitor);
                            parallel_releases.push(task);
                        } else if monitoring_still_valid(&task, &monitor) {
                            let cover_visible = task.cover == 0
                                || unsafe {
                                    IsWindowVisible(hwnd_from_isize(task.cover)).as_bool()
                                };
                            if cover_visible {
                                task.phase = LeasePhase::Monitoring(monitor);
                                task.next_check =
                                    std::time::Instant::now() + LEASE_MONITOR_INTERVAL;
                                remaining.push(task);
                            } else {
                                restore_if_unchanged(&task, &monitor);
                                finish_lease(&task.control);
                            }
                        } else {
                            finish_lease(&task.control);
                        }
                    }
                    LeasePhase::Monitoring(_) => remaining.push(task),
                }
            }
            if !parallel_releases.is_empty() {
                // Closing the cockpit drops all auto-live handles at once. Restore their
                // placements concurrently (only for this short teardown) so one slow app
                // does not serialize the exit behind every other restored window.
                std::thread::scope(|scope| {
                    for task in &parallel_releases {
                        scope.spawn(move || {
                            if let LeasePhase::Monitoring(monitor) = &task.phase {
                                restore_if_unchanged(task, monitor);
                                finish_lease(&task.control);
                            }
                        });
                    }
                });
            }
            let mut state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
            state.tasks.extend(remaining);
        }

        let state = shared.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.wake_epoch != epoch {
            continue;
        }
        if state.tasks.is_empty() {
            drop(shared.wake.wait(state).unwrap_or_else(|e| e.into_inner()));
            continue;
        }
        let now = std::time::Instant::now();
        let next_due = state
            .tasks
            .iter()
            .map(|task| match task.phase {
                LeasePhase::Starting => now,
                LeasePhase::Monitoring(_) => task.next_check,
            })
            .min();
        if let Some(due) = next_due {
            if due > now {
                drop(
                    shared
                        .wake
                        .wait_timeout(state, due - now)
                        .unwrap_or_else(|e| e.into_inner()),
                );
            }
        }
    }
}

/// Performs the non-blocking initial restore/reflow. Returns monitoring state only
/// after the window is visible and in its expected geometry.
fn begin_lease(task: &LeaseTask) -> Option<MonitoringState> {
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        HWND_BOTTOM, IsZoomed, SetWindowPlacement, SetWindowPos, ShowWindow, SWP_NOACTIVATE,
        SWP_NOMOVE, SWP_NOSIZE, SW_SHOWNOACTIVATE, WPF_RESTORETOMAXIMIZED,
    };
    let (hwnd, pid, cover, auto, resize_aspect) = (
        task.hwnd,
        task.pid,
        task.cover,
        task.auto,
        task.resize_aspect,
    );
    let target = hwnd_from_isize(hwnd);
    unsafe {
        let original = crate::windows::window_restore_rect(hwnd)?;
        let source_eligible = if cover == 0 {
            dock_source_eligible(hwnd, pid)
        } else {
            covered_source(cover, hwnd, pid, original, auto)
        };
        if !source_eligible
            || !IsIconic(target).as_bool()
            || task.control.stop_reason() != LEASE_ACTIVE
        {
            return None;
        }
        let mut original_placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(target, &mut original_placement).is_err() {
            return None;
        }
        let restore = |placement: &WINDOWPLACEMENT| {
            restore_original(hwnd, pid, resize_aspect, placement);
        };
        // Normalize maximized sources without SW_RESTORE activating the application.
        if resize_aspect.is_some()
            && original_placement.flags.0 & WPF_RESTORETOMAXIMIZED.0 != 0
        {
            let mut normal = original_placement;
            normal.flags.0 &= !WPF_RESTORETOMAXIMIZED.0;
            normal.showCmd = SW_SHOWNOACTIVATE.0 as u32;
            if SetWindowPlacement(target, &normal).is_err() {
                return None;
            }
        } else {
            let _ = ShowWindow(target, SW_SHOWNOACTIVATE);
        }
        if !crate::windows::window_belongs_to_process(hwnd, pid)
            || crate::windows::is_window_foreground(hwnd)
            || IsIconic(target).as_bool()
            || task.control.stop_reason() == LEASE_TAKEOVER
        {
            return None;
        }
        if auto {
            let _ = SetWindowPos(
                target,
                Some(HWND_BOTTOM),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        let mut rect = RECT::default();
        if GetWindowRect(target, &mut rect).is_err() {
            restore(&original_placement);
            return None;
        }
        if let Some(aspect) = resize_aspect {
            if aspect.is_finite()
                && (0.35..=5.0).contains(&aspect)
                && !crate::windows::is_window_foreground(hwnd)
                && crate::windows::window_belongs_to_process(hwnd, pid)
                && crate::windows::window_restore_rect(hwnd) == Some(original)
                && !IsZoomed(target).as_bool()
            {
                let normal_w = original.width();
                let dpi = GetDpiForWindow(target);
                let dpi_scale: f32 = if dpi >= 96 { dpi as f32 / 96.0 } else { 1.0 };
                let desired_w = ((1200.0 * dpi_scale).round() as i32).max(normal_w);
                // DWM thumbnails display the visible frame, excluding invisible resize
                // borders. If we sized the outer window to `aspect`, the visible frame
                // would be slightly wider than the card and DWM would letterbox it with
                // black bars. Measure those insets and make the VISIBLE frame match the
                // card aspect exactly (falling back to zero insets when DWM can't tell).
                let mut window_rect = RECT::default();
                let mut frame_rect = RECT::default();
                let (inset_l, inset_t, inset_r, inset_b) = if GetWindowRect(
                    target,
                    &mut window_rect,
                )
                .is_ok()
                    && DwmGetWindowAttribute(
                        target,
                        DWMWA_EXTENDED_FRAME_BOUNDS,
                        &mut frame_rect as *mut RECT as *mut c_void,
                        size_of::<RECT>() as u32,
                    )
                    .is_ok()
                {
                    (
                        (frame_rect.left - window_rect.left).clamp(0, 32),
                        (frame_rect.top - window_rect.top).clamp(0, 32),
                        (window_rect.right - frame_rect.right).clamp(0, 32),
                        (window_rect.bottom - frame_rect.bottom).clamp(0, 32),
                    )
                } else {
                    (0, 0, 0, 0)
                };
                let mut bounds = RECT::default();
                let available = if GetWindowRect(hwnd_from_isize(cover), &mut bounds).is_ok()
                    && rect.left >= bounds.left
                    && rect.top >= bounds.top
                {
                    (
                        bounds.right.saturating_sub(rect.left),
                        bounds.bottom.saturating_sub(rect.top),
                    )
                } else {
                    (0, 0)
                };
                if let Some((resized_width, height)) = reflow_outer_size(
                    desired_w,
                    aspect,
                    (inset_l, inset_t, inset_r, inset_b),
                    available,
                ) {
                    if task.control.stop_reason() == LEASE_TAKEOVER
                        || crate::windows::is_window_foreground(hwnd)
                        || !crate::windows::window_belongs_to_process(hwnd, pid)
                        || crate::windows::window_restore_rect(hwnd) != Some(original)
                    {
                        return None;
                    }
                    let _ = SetWindowPos(
                        target,
                        Some(HWND_BOTTOM),
                        0,
                        0,
                        resized_width,
                        height,
                        SWP_NOMOVE | SWP_NOACTIVATE,
                    );

                    if GetWindowRect(target, &mut rect).is_err() {
                        restore(&original_placement);
                        return None;
                    }
                }
            }
        }
        let Some(expected_restore) = crate::windows::window_restore_rect(hwnd) else {
            restore(&original_placement);
            return None;
        };
        if resize_aspect.is_none() && expected_restore != original {
            return None;
        }
        Some(MonitoringState {
            original_placement,
            rect,
            expected_restore,
        })
    }
}

unsafe fn restore_original(
    hwnd: isize,
    pid: u32,
    resize_aspect: Option<f32>,
    original_placement: &WINDOWPLACEMENT,
) {
    use windows::Win32::UI::WindowsAndMessaging::{
        SetWindowPlacement, ShowWindow, SW_SHOWMINNOACTIVE,
    };
    let target = hwnd_from_isize(hwnd);
    if crate::windows::window_belongs_to_process(hwnd, pid)
        && !crate::windows::is_window_foreground(hwnd)
    {
        unsafe {
            if resize_aspect.is_some() {
                let _ = SetWindowPlacement(target, original_placement);
            } else {
                let _ = ShowWindow(target, SW_SHOWMINNOACTIVE);
            }
        }
    }
}

fn monitoring_still_valid(task: &LeaseTask, monitor: &MonitoringState) -> bool {
    let target = hwnd_from_isize(task.hwnd);
    let mut now = RECT::default();
    unsafe {
        crate::windows::window_belongs_to_process(task.hwnd, task.pid)
            && IsWindowVisible(target).as_bool()
            && !IsIconic(target).as_bool()
            && !crate::windows::is_window_foreground(task.hwnd)
            && GetWindowRect(target, &mut now).is_ok()
            && now == monitor.rect
            && crate::windows::window_restore_rect(task.hwnd) == Some(monitor.expected_restore)
    }
}

fn restore_if_unchanged(task: &LeaseTask, monitor: &MonitoringState) {
    if task.control.stop_reason() == LEASE_TAKEOVER || !monitoring_still_valid(task, monitor) {
        return;
    }
    unsafe {
        restore_original(
            task.hwnd,
            task.pid,
            task.resize_aspect,
            &monitor.original_placement,
        );
    }
}

impl StageLivePreview {
    pub fn finished(&self) -> bool {
        self.control.finished.load(Ordering::Acquire)
    }

    /// A real user action transfers ownership. Dropping without this signal
    /// requests re-minimization instead.
    pub fn take_over(self) {
        if self.control.finished.load(Ordering::Acquire) {
            return;
        }
        signal_lease(&self.shared, &self.control, LEASE_TAKEOVER);
    }

    pub fn start(cover: isize, hwnd: isize, pid: u32) -> Option<Self> {
        Self::begin(cover, hwnd, pid, false, None)
    }

    /// Do not mount a real window until the previous worker has restored its placement.
    pub fn busy(hwnd: isize) -> bool {
        ACTIVE.lock().map_or(true, |active| active.contains(&hwnd))
    }

    pub fn start_auto(cover: isize, hwnd: isize, pid: u32, aspect: Option<f32>) -> Option<Self> {
        Self::begin(cover, hwnd, pid, true, aspect)
    }

    /// Experimental Dock hover preview: restore a minimized window temporarily for a live
    /// DWM thumbnail without resizing or moving it. The caller owns the lease for as long
    /// as the hover preview is open; dropping it re-minimizes unless the user took over.
    pub fn start_dock_preview(hwnd: isize, pid: u32) -> Option<Self> {
        Self::begin(0, hwnd, pid, true, None)
    }

    fn begin(cover: isize, hwnd: isize, pid: u32, auto: bool, resize_aspect: Option<f32>) -> Option<Self> {
        let supervisor = SUPERVISOR.as_ref()?;
        {
            let mut active = ACTIVE.lock().ok()?;
            if active.len() >= 32 || (!auto && !active.is_empty()) || !active.insert(hwnd) {
                return None;
            }
        }
        let control = Arc::new(LeaseControl {
            hwnd,
            finished: AtomicBool::new(false),
            stop: AtomicU8::new(LEASE_ACTIVE),
        });
        supervisor.enqueue(LeaseTask {
            hwnd,
            pid,
            cover,
            auto,
            resize_aspect,
            control: control.clone(),
            phase: LeasePhase::Starting,
            next_check: std::time::Instant::now(),
        });
        Some(Self {
            hwnd,
            pid,
            control,
            shared: supervisor.shared.clone(),
        })
    }
}

impl Drop for StageLivePreview {
    fn drop(&mut self) {
        if self.control.finished.load(Ordering::Acquire) {
            return;
        }
        signal_lease(&self.shared, &self.control, LEASE_CANCEL_RESTORE);
    }
}

fn covered_source(
    cover: isize, hwnd: isize, pid: u32, original: macdesk_core::dock_metrics::ScreenRect, auto: bool,
) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, GWL_EXSTYLE, WS_EX_TOPMOST, WS_EX_TOOLWINDOW,
        WPF_RESTORETOMAXIMIZED,
    };
    use windows::Win32::Graphics::Gdi::{
        GetMonitorInfoW, MonitorFromWindow, MONITORINFO, MONITOR_DEFAULTTONEAREST,
    };
    let wall = hwnd_from_isize(cover);
    let target = hwnd_from_isize(hwnd);
    let mut bounds = RECT::default();
    let mut placement = WINDOWPLACEMENT { length: size_of::<WINDOWPLACEMENT>() as u32, ..Default::default() };
    let mut cloaked = 0u32;
    unsafe {
        let monitor = MonitorFromWindow(target, MONITOR_DEFAULTTONEAREST);
        let mut info = MONITORINFO { cbSize: size_of::<MONITORINFO>() as u32, ..Default::default() };
        if !GetMonitorInfoW(monitor, &mut info).as_bool() { return false; }
        let style = GetWindowLongPtrW(target, GWL_EXSTYLE) as u32;
        let (dx, dy) = if style & WS_EX_TOOLWINDOW.0 != 0 { (0, 0) } else {
            (info.rcWork.left - info.rcMonitor.left, info.rcWork.top - info.rcMonitor.top)
        };
        crate::windows::window_belongs_to_process(cover, std::process::id())
            && crate::windows::window_belongs_to_process(hwnd, pid)
            && IsWindowVisible(wall).as_bool() && !IsIconic(wall).as_bool()
            && GetWindowLongPtrW(wall, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize != 0
            && IsWindowVisible(target).as_bool() && !IsHungAppWindow(target).as_bool()
            && GetWindowLongPtrW(target, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize == 0
            && DwmGetWindowAttribute(target, DWMWA_CLOAKED, &mut cloaked as *mut _ as *mut c_void, 4).is_ok()
            && cloaked == 0 && GetWindowPlacement(target, &mut placement).is_ok()
            && GetWindowRect(wall, &mut bounds).is_ok()
            && (placement.flags.0 & WPF_RESTORETOMAXIMIZED.0 == 0
                || (auto && bounds.left <= info.rcWork.left && bounds.top <= info.rcWork.top
                    && bounds.right >= info.rcWork.right && bounds.bottom >= info.rcWork.bottom))
            && original.left.saturating_add(dx) >= bounds.left && original.top.saturating_add(dy) >= bounds.top
            && original.right.saturating_add(dx) <= bounds.right && original.bottom.saturating_add(dy) <= bounds.bottom
    }
}

/// Dock hover restoration does not need a covering cockpit rectangle and must never resize
/// the source, so it only requires a healthy, normal, non-topmost application window.
fn dock_source_eligible(hwnd: isize, pid: u32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, GWL_EXSTYLE, WS_EX_TOPMOST,
    };
    let target = hwnd_from_isize(hwnd);
    let mut cloaked = 0u32;
    unsafe {
        crate::windows::window_belongs_to_process(hwnd, pid)
            && IsWindowVisible(target).as_bool()
            && !IsHungAppWindow(target).as_bool()
            && GetWindowLongPtrW(target, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize == 0
            && DwmGetWindowAttribute(
                target,
                DWMWA_CLOAKED,
                &mut cloaked as *mut u32 as *mut c_void,
                size_of::<u32>() as u32,
            )
            .is_ok()
            && cloaked == 0
    }
}

/// Returns the raw window rect; kept private helper for callers that need it.
#[allow(dead_code)]
pub fn window_hwnd(hwnd_id: isize) -> HWND {
    hwnd_from_isize(hwnd_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rejected_preview_releases_dc_and_bitmap() {
        use windows::Win32::Graphics::Gdi::{GetCurrentObject, OBJ_BITMAP};
        unsafe {
            let dc = CreateCompatibleDC(None);
            let dib = Dib::new(dc, 32, 32).unwrap();
            let bitmap = dib.bitmap;
            assert_eq!(dib.pixels().unwrap().len(), 32 * 32 * 4);
            assert_eq!(GetCurrentObject(dc, OBJ_BITMAP), bitmap.into());
            drop(dib);
            assert!(GetCurrentObject(dc, OBJ_BITMAP).is_invalid());
        }
    }

    #[test]
    fn cropped_rows_preserve_edges_without_copying_the_source() {
        for (width, height) in [(3, 2), (720, 480)] {
            let row = width * 4;
            let stride = row + 12;
            let mut src = vec![0; stride * height];
            let mut expected = Vec::new();
            for (n, line) in src.chunks_mut(stride).enumerate() {
                line[4..4 + row].fill(60 + (n % 110) as u8);
                expected.extend_from_slice(&line[4..4 + row]);
            }
            let crop = make_strided_bitmap(&src[4..], width as u32, height as u32, stride).unwrap();
            let full = make_bitmap(&expected, width as u32, height as u32).unwrap();
            assert_eq!(crop.pixels, full.pixels);
            assert!(make_strided_bitmap(&src[4..src.len()-9], width as u32, height as u32, stride).is_none());
        }
    }

    #[test]
    fn restoring_windows_cannot_publish_blank_frames() {
        let mut pixels = [255u8; 4].repeat(640 * 360);
        pixels[..640 * 40 * 4].fill(65);
        assert!(make_bitmap(&pixels, 640, 360).is_none());
        pixels[640 * 120 * 4..640 * 200 * 4].fill(83);
        assert!(make_bitmap(&pixels, 640, 360).is_some());
    }

    #[test]
    fn borrowed_frame_produces_owned_opaque_thumbnail() {
        let src = [12, 34, 56, 0].repeat(960 * 640);
        let bmp = make_bitmap(&src, 960, 640).unwrap();
        assert_eq!((bmp.width, bmp.height), (480, 320));
        assert_eq!(bmp.pixels, [12, 34, 56, 255].repeat(480 * 320));
        assert!(make_bitmap(&[0; 4], 1, 1).is_none());
        assert_eq!(make_bitmap(&src[..4], 1, 1).unwrap().pixels, [12, 34, 56, 255]);
    }

    #[test]
    fn near_black_ratio_rejects_titlebar_only_frames() {
        // Mostly black body with a small non-black title strip.
        let mut pixels = vec![0u8; 100 * 100 * 4];
        for p in pixels[..300 * 4].chunks_exact_mut(4) {
            p[0] = 200;
            p[1] = 200;
            p[2] = 200;
            p[3] = 255;
        }
        assert!(near_black_ratio(&pixels) > 0.95);
        // A normal dark UI page still has plenty of non-black pixels.
        for p in pixels.chunks_exact_mut(4).step_by(7) {
            p[0] = 60;
            p[1] = 60;
            p[2] = 90;
        }
        assert!(near_black_ratio(&pixels) < 0.95);
    }

    #[test]
    fn unpainted_chrome_body_stub_is_rejected() {
        let (w, h) = (400u32, 300u32);
        let mut stub = vec![0u8; (w * h * 4) as usize];
        for y in 0..50 {
            for x in 0..w {
                let i = ((y * w + x) * 4) as usize;
                stub[i] = 80;
                stub[i + 1] = 120;
                stub[i + 2] = 200;
                stub[i + 3] = 255;
            }
        }
        assert!(looks_like_unpainted_body(&stub, w, h));
        // A real page with text/graphics in the body is kept.
        for y in (80..h).step_by(24) {
            for x in (20..w - 20).step_by(18) {
                let i = ((y * w + x) * 4) as usize;
                stub[i] = 30;
                stub[i + 1] = 30;
                stub[i + 2] = 30;
            }
        }
        assert!(!looks_like_unpainted_body(&stub, w, h));
        let white_stub = vec![255u8; (w * h * 4) as usize];
        assert!(looks_like_unpainted_body(&white_stub, w, h));
    }

    #[test]
    fn bilinear_preserves_edges_rounding_and_opaque_alpha() {
        let pixels = [0, 255, 0, 0, 255, 0, 255, 0, 255, 0, 255, 0, 0, 255, 0, 0];
        assert_eq!(opaque_bilinear(&pixels, 2, 2, 8, 1, 1), [128, 128, 128, 255]);
        assert_eq!(opaque_bilinear(&[255; 16], 2, 2, 8, 1, 1), [255; 4]);
        assert_eq!(opaque_bilinear(&pixels[..8], 1, 2, 4, 1, 1), [128, 128, 128, 255]);
        assert_eq!(opaque_bilinear(&pixels[..8], 2, 1, 8, 2, 1), [0, 255, 0, 255, 255, 0, 255, 255]);
    }

    #[test]
    fn stage_preserves_one_pixel_detail_without_changing_dock_limits() {
        let (w, h) = (960, 540);
        let pixels: Vec<u8> = [40, 50, 60, 255, 210, 220, 230, 255].repeat(480 * 540);
        let stage = convert_frame(&pixels, w, h, 3840, fit_pixels(w, h, (960, 640)).unwrap()).unwrap();
        assert_eq!(stage.pixels, pixels);
        let dock = make_bitmap(&pixels, w, h).unwrap();
        assert_eq!((dock.width, dock.height), (480, 270));
        assert_eq!(fit_pixels(2160, 3840, (896, 1024)), Some((576, 1024)));
        assert_eq!(fit_pixels(128, 100, (960, 540)), Some((128, 100)));
        assert_eq!(fit_pixels(128, 100, (0, 540)), None);
    }

    #[test]
    fn preview_scales_to_fit_limit_without_upscaling() {
        assert_eq!(scaled_size(1920, 1080), Some((480, 270)));
        assert_eq!(scaled_size(300, 200), Some((300, 200)));
        assert_eq!(scaled_size(0, 200), None);
    }

    #[test]
    fn reflow_outer_size_gives_the_visible_frame_the_card_aspect() {
        let aspect = 16.0 / 9.0;
        let (w, h) = reflow_outer_size(1400, aspect, (8, 7, 8, 7), (1920, 1080)).expect("reflow size");
        let visible_w = (w - 16) as f32;
        let visible_h = (h - 14) as f32;
        assert!(
            (visible_w / visible_h - aspect).abs() < 0.002,
            "visible frame must match card aspect to avoid DWM black bars: {w}x{h}"
        );
        assert_eq!(reflow_outer_size(1400, f32::NAN, (0, 0, 0, 0), (1920, 1080)), None);
    }

    #[test]
    fn reflow_stays_within_the_cover() {
        for aspect in [0.4, 1.0, 1.6, 3.0] {
            let (w, h) = reflow_outer_size(1800, aspect, (8, 0, 8, 8), (800, 600)).unwrap();
            assert!(w <= 800 && h <= 600);
            assert!(((w - 16) as f32 / (h - 8) as f32 - aspect).abs() < 0.01);
        }
        assert!(reflow_outer_size(1200, 1.0, (0, 0, 0, 0), (90, 100)).is_none());
    }
}
