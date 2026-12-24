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
use std::path::Path;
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
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SetWindowPlacement, WINDOWPLACEMENT,
};
use windows_core::Interface;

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

#[derive(Clone, Copy)]
struct WgcColorMode {
    hdr: bool,
    sdr_white_scale: f32,
}

/// Detects whether the window sits on an HDR-composited output (scRGB/HDR10), and if so
/// reads the user's SDR-white multiplier so scRGB frames can be normalized before tone mapping.
fn wgc_color_mode(
    device: &windows::Win32::Graphics::Direct3D11::ID3D11Device,
    hwnd: HWND,
) -> WgcColorMode {
    use windows::Win32::Graphics::Dxgi::Common::{
        DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709, DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020,
    };
    use windows::Win32::Graphics::Dxgi::{IDXGIAdapter, IDXGIOutput6, IDXGIDevice};
    use windows::Win32::Graphics::Gdi::{MonitorFromWindow, MONITOR_DEFAULTTONEAREST};

    let monitor = unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) };
    let hdr = (|| -> Option<bool> {
        let dxgi: IDXGIDevice = device.cast().ok()?;
        unsafe {
            let adapter: IDXGIAdapter = dxgi.GetAdapter().ok()?;
            for index in 0..32u32 {
                let output = adapter.EnumOutputs(index).ok()?;
                let Ok(output6) = output.cast::<IDXGIOutput6>() else {
                    continue;
                };
                let Ok(desc) = output6.GetDesc1() else {
                    continue;
                };
                if desc.Monitor == monitor {
                    return Some(matches!(
                        desc.ColorSpace,
                        DXGI_COLOR_SPACE_RGB_FULL_G10_NONE_P709
                            | DXGI_COLOR_SPACE_RGB_FULL_G2084_NONE_P2020
                    ));
                }
            }
        }
        None
    })()
    .unwrap_or(false);
    WgcColorMode {
        hdr,
        sdr_white_scale: if hdr {
            monitor_sdr_white_scale(monitor).unwrap_or(2.5)
        } else {
            1.0
        },
    }
}

fn monitor_sdr_white_scale(
    monitor: windows::Win32::Graphics::Gdi::HMONITOR,
) -> Option<f32> {
    use windows::Win32::Devices::Display::{
        DisplayConfigGetDeviceInfo, GetDisplayConfigBufferSizes, QueryDisplayConfig,
        DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL, DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME,
        DISPLAYCONFIG_MODE_INFO, DISPLAYCONFIG_PATH_INFO, DISPLAYCONFIG_SDR_WHITE_LEVEL,
        DISPLAYCONFIG_SOURCE_DEVICE_NAME, QDC_ONLY_ACTIVE_PATHS,
    };
    use windows::Win32::Graphics::Gdi::{GetMonitorInfoW, MONITORINFOEXW};

    unsafe {
        let mut info = MONITORINFOEXW::default();
        info.monitorInfo.cbSize = size_of::<MONITORINFOEXW>() as u32;
        if !GetMonitorInfoW(monitor, &mut info.monitorInfo).as_bool() {
            return None;
        }
        let mut path_count = 0u32;
        let mut mode_count = 0u32;
        if GetDisplayConfigBufferSizes(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            &mut mode_count,
        )
        .0
            != 0
            || path_count == 0
            || path_count > 64
        {
            return None;
        }
        let mut paths = vec![DISPLAYCONFIG_PATH_INFO::default(); path_count as usize];
        let mut modes = vec![DISPLAYCONFIG_MODE_INFO::default(); mode_count as usize];
        if QueryDisplayConfig(
            QDC_ONLY_ACTIVE_PATHS,
            &mut path_count,
            paths.as_mut_ptr(),
            &mut mode_count,
            modes.as_mut_ptr(),
            None,
        )
        .0
            != 0
        {
            return None;
        }
        for path in paths.iter().take(path_count as usize) {
            let mut source = DISPLAYCONFIG_SOURCE_DEVICE_NAME::default();
            source.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SOURCE_NAME;
            source.header.size = size_of::<DISPLAYCONFIG_SOURCE_DEVICE_NAME>() as u32;
            source.header.adapterId = path.sourceInfo.adapterId;
            source.header.id = path.sourceInfo.id;
            if DisplayConfigGetDeviceInfo(&mut source.header) != 0
                || source.viewGdiDeviceName != info.szDevice
            {
                continue;
            }
            let mut level = DISPLAYCONFIG_SDR_WHITE_LEVEL::default();
            level.header.r#type = DISPLAYCONFIG_DEVICE_INFO_GET_SDR_WHITE_LEVEL;
            level.header.size = size_of::<DISPLAYCONFIG_SDR_WHITE_LEVEL>() as u32;
            level.header.adapterId = path.targetInfo.adapterId;
            level.header.id = path.targetInfo.id;
            if DisplayConfigGetDeviceInfo(&mut level.header) == 0 && level.SDRWhiteLevel > 0 {
                // SDRWhiteLevel is (SDR white nits / 80) * 1000, which is also the scRGB
                // multiplier of SDR white in a linear frame (e.g. 200 nits -> 2.5).
                return Some((level.SDRWhiteLevel as f32 / 1000.0).clamp(0.5, 8.0));
            }
        }
        None
    }
}

fn f16_to_f32(half: u16) -> f32 {
    let sign = ((half as u32) & 0x8000) << 16;
    let exp = ((half >> 10) & 0x1f) as i32;
    let mant = (half & 0x03ff) as u32;
    let bits = if exp == 0 {
        if mant == 0 {
            sign
        } else {
            let mut e = -14i32;
            let mut m = mant;
            while m & 0x400 == 0 {
                m <<= 1;
                e -= 1;
            }
            sign | (((e + 127) as u32) << 23) | ((m & 0x3ff) << 13)
        }
    } else if exp == 31 {
        sign | 0x7f80_0000 | (mant << 13)
    } else {
        sign | (((exp - 15 + 127) as u32) << 23) | (mant << 13)
    };
    f32::from_bits(bits)
}

fn linear_to_srgb_u8(linear: f32) -> u8 {
    let x = if linear.is_finite() {
        linear.clamp(0.0, 1.0)
    } else {
        0.0
    };
    let s = if x <= 0.003_130_8 {
        12.92 * x
    } else {
        1.055 * x.powf(1.0 / 2.4) - 0.055
    };
    (s * 255.0).round().clamp(0.0, 255.0) as u8
}

/// scRGB uses 1.0 = 80 nits; SDR white is `sdr_white_scale` (typically 2.5 for 200 nits).
/// Normalize so SDR white = 1.0, then roll off HDR highlights only (values > 0.95) instead
/// of clipping them channel-by-channel at 1.0.
fn tone_map_scrgb_channel(nits80: f32, sdr_white_scale: f32) -> u8 {
    if !nits80.is_finite() {
        return 0;
    }
    let x = (nits80 / sdr_white_scale.max(0.05)).max(0.0);
    let mapped = if x <= 0.95 {
        x
    } else {
        0.95 + 0.05 * (1.0 - (-(x - 0.95) / 0.05).exp())
    };
    linear_to_srgb_u8(mapped)
}

/// Down-samples an FP16 linear (scRGB) capture to the preview bounds and converts it to
/// opaque BGRA8 sRGB. Sampling happens before tone mapping so 4K windows stay cheap.
fn convert_hdr_frame(
    src: &[u8],
    width: u32,
    height: u32,
    stride: usize,
    bounds: (u32, u32),
    sdr_white_scale: f32,
) -> Option<IconBitmap> {
    if width < 2 || height < 2 || stride < width as usize * 8 {
        return None;
    }
    let required = (height as usize - 1)
        .checked_mul(stride)?
        .checked_add(width as usize * 8)?;
    if src.len() < required {
        return None;
    }
    let (dw, dh) = fit_pixels(width, height, bounds)?;
    let axis = |i: u32, from: u32, to: u32| {
        let pos = ((i as f64 + 0.5) * from as f64 / to as f64 - 0.5)
            .clamp(0.0, (from - 1) as f64);
        let lo = pos as usize;
        (
            lo,
            (lo + 1).min(from as usize - 1),
            (pos - lo as f64) as f32,
        )
    };
    let channel = |x: usize, y: usize, c: usize| -> f32 {
        let off = y * stride + x * 8 + c * 2;
        f16_to_f32(u16::from_le_bytes([src[off], src[off + 1]]))
    };
    let mut out = vec![255u8; dw as usize * dh as usize * 4];
    for (y, row) in out.chunks_exact_mut(dw as usize * 4).enumerate() {
        let (y0, y1, ty) = axis(y as u32, height, dh);
        let w00 = 1.0 - ty;
        for (x, pixel) in row.chunks_exact_mut(4).enumerate() {
            let (x0, x1, tx) = axis(x as u32, width, dw);
            let top_l = w00 * (1.0 - tx);
            let top_r = w00 * tx;
            let bot_l = ty * (1.0 - tx);
            let bot_r = ty * tx;
            let mut rgb = [0f32; 3];
            for (c, channel_out) in rgb.iter_mut().enumerate() {
                *channel_out = channel(x0, y0, c) * top_l
                    + channel(x1, y0, c) * top_r
                    + channel(x0, y1, c) * bot_l
                    + channel(x1, y1, c) * bot_r;
            }
            let r = tone_map_scrgb_channel(rgb[0], sdr_white_scale);
            let g = tone_map_scrgb_channel(rgb[1], sdr_white_scale);
            let b = tone_map_scrgb_channel(rgb[2], sdr_white_scale);
            pixel[0] = b;
            pixel[1] = g;
            pixel[2] = r;
            pixel[3] = 255;
        }
    }
    if out.chunks_exact(4).all(|p| p[0] == 0 && p[1] == 0 && p[2] == 0)
        || looks_like_unpainted_body(&out, dw, dh)
    {
        return None;
    }
    Some(IconBitmap {
        width: dw,
        height: dh,
        pixels: out,
    })
}

/// Windows Graphics Capture window session. Captures the DWM-composited window (including
/// Chromium hardware-video layers that PrintWindow leaves black). HDR capture is deliberately
/// left disabled so WGC returns the compositor's tone-mapped SDR BGRA frame instead of raw
/// scRGB values that would appear overexposed.
pub struct WgcWindowCapture {
    device: windows::Win32::Graphics::Direct3D11::ID3D11Device,
    context: windows::Win32::Graphics::Direct3D11::ID3D11DeviceContext,
    pool: windows::Graphics::Capture::Direct3D11CaptureFramePool,
    session: windows::Graphics::Capture::GraphicsCaptureSession,
    sdr_white_scale: f32,
    #[allow(clippy::type_complexity)]
    staging: Option<(
        u32,
        u32,
        windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT,
        windows::Win32::Graphics::Direct3D11::ID3D11Texture2D,
    )>,
}

impl Drop for WgcWindowCapture {
    fn drop(&mut self) {
        let _ = self.session.Close();
        let _ = self.pool.Close();
    }
}

impl WgcWindowCapture {
    pub fn new(hwnd_id: isize) -> Option<Self> {
        use windows::Graphics::Capture::{Direct3D11CaptureFramePool, GraphicsCaptureItem};
        use windows::Graphics::DirectX::Direct3D11::IDirect3DDevice;
        use windows::Graphics::DirectX::DirectXPixelFormat;
        use windows::Win32::Foundation::HMODULE;
        use windows::Win32::Graphics::Direct3D::{
            D3D_DRIVER_TYPE_HARDWARE, D3D_DRIVER_TYPE_WARP, D3D_FEATURE_LEVEL_11_0,
            D3D_FEATURE_LEVEL_11_1,
        };
        use windows::Win32::Graphics::Direct3D11::{
            D3D11CreateDevice, D3D11_CREATE_DEVICE_BGRA_SUPPORT, D3D11_SDK_VERSION,
            ID3D11Device, ID3D11DeviceContext,
        };
        use windows::Win32::Graphics::Dxgi::IDXGIDevice;
        use windows::Win32::System::WinRT::Direct3D11::CreateDirect3D11DeviceFromDXGIDevice;
        use windows::Win32::System::WinRT::Graphics::Capture::IGraphicsCaptureItemInterop;
        use windows::Win32::System::WinRT::{RoInitialize, RO_INIT_MULTITHREADED};

        let hwnd = hwnd_from_isize(hwnd_id);
        if hwnd.0.is_null() {
            return None;
        }
        unsafe {
            // WGC/WinRT activation needs a Windows Runtime apartment on this worker thread.
            let _ = RoInitialize(RO_INIT_MULTITHREADED);
            let levels = [D3D_FEATURE_LEVEL_11_1, D3D_FEATURE_LEVEL_11_0];
            let mut device: Option<ID3D11Device> = None;
            let mut context: Option<ID3D11DeviceContext> = None;
            let mut result = D3D11CreateDevice(
                None,
                D3D_DRIVER_TYPE_HARDWARE,
                HMODULE::default(),
                D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                Some(&levels),
                D3D11_SDK_VERSION,
                Some(&mut device),
                None,
                Some(&mut context),
            );
            if result.is_err() || device.is_none() || context.is_none() {
                device = None;
                context = None;
                result = D3D11CreateDevice(
                    None,
                    D3D_DRIVER_TYPE_WARP,
                    HMODULE::default(),
                    D3D11_CREATE_DEVICE_BGRA_SUPPORT,
                    Some(&levels),
                    D3D11_SDK_VERSION,
                    Some(&mut device),
                    None,
                    Some(&mut context),
                );
            }
            result.ok()?;
            let device = device?;
            let context = context?;
            let dxgi: IDXGIDevice = device.cast().ok()?;
            let inspectable = CreateDirect3D11DeviceFromDXGIDevice(&dxgi).ok()?;
            let winrt_device: IDirect3DDevice = inspectable.cast().ok()?;
            let interop: IGraphicsCaptureItemInterop =
                windows::core::factory::<GraphicsCaptureItem, IGraphicsCaptureItemInterop>().ok()?;
            let item: GraphicsCaptureItem = interop.CreateForWindow(hwnd).ok()?;
            let size = item.Size().ok()?;
            if size.Width < 16 || size.Height < 16 {
                return None;
            }
            let mode = wgc_color_mode(&device, hwnd);
            // On HDR outputs WGC must be asked for the FP16 scRGB pool; the 8-bit pool has
            // already clipped/washed out HDR highlights before we can tone map it.
            let mut formats = Vec::with_capacity(2);
            if mode.hdr {
                formats.push(windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT);
            }
            formats.push(windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_B8G8R8A8_UNORM);
            let mut chosen = None;
            for format in formats {
                let pixel_format = if format
                    == windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT
                {
                    DirectXPixelFormat::R16G16B16A16Float
                } else {
                    DirectXPixelFormat::B8G8R8A8UIntNormalized
                };
                let Ok(pool) =
                    Direct3D11CaptureFramePool::CreateFreeThreaded(&winrt_device, pixel_format, 2, size)
                else {
                    continue;
                };
                let Ok(session) = pool.CreateCaptureSession(&item) else {
                    let _ = pool.Close();
                    continue;
                };
                let _ = session.SetIsCursorCaptureEnabled(false);
                let _ = session.SetIsBorderRequired(false);
                if session.StartCapture().is_ok() {
                    chosen = Some((format, pool, session));
                    break;
                }
                let _ = session.Close();
                let _ = pool.Close();
            }
            let (format, pool, session) = chosen?;
            let sdr_white_scale = if format
                == windows::Win32::Graphics::Dxgi::Common::DXGI_FORMAT_R16G16B16A16_FLOAT
            {
                mode.sdr_white_scale
            } else {
                1.0
            };
            Some(Self {
                device,
                context,
                pool,
                session,
                sdr_white_scale,
                staging: None,
            })
        }
    }

    pub fn capture(&mut self, bounds: (u32, u32)) -> Option<IconBitmap> {
        let deadline = std::time::Instant::now() + Duration::from_millis(550);
        loop {
            if let Ok(frame) = self.pool.TryGetNextFrame() {
                if let Some(bitmap) = self.decode_frame(&frame, bounds) {
                    return Some(bitmap);
                }
            }
            if std::time::Instant::now() >= deadline {
                return None;
            }
            std::thread::sleep(Duration::from_millis(8));
        }
    }

    fn decode_frame(
        &mut self,
        frame: &windows::Graphics::Capture::Direct3D11CaptureFrame,
        bounds: (u32, u32),
    ) -> Option<IconBitmap> {
        use windows::Win32::Graphics::Direct3D11::{
            D3D11_CPU_ACCESS_READ, D3D11_MAPPED_SUBRESOURCE, D3D11_MAP_READ,
            D3D11_TEXTURE2D_DESC, D3D11_USAGE_STAGING, ID3D11Texture2D,
        };
        use windows::Win32::Graphics::Dxgi::Common::{
            DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_FORMAT_R16G16B16A16_FLOAT, DXGI_SAMPLE_DESC,
        };
        use windows::Win32::System::WinRT::Direct3D11::IDirect3DDxgiInterfaceAccess;

        let surface = frame.Surface().ok()?;
        let access: IDirect3DDxgiInterfaceAccess = surface.cast().ok()?;
        let texture: ID3D11Texture2D = unsafe { access.GetInterface() }.ok()?;
        let mut desc = D3D11_TEXTURE2D_DESC::default();
        unsafe { texture.GetDesc(&mut desc) };
        if !matches!(
            desc.Format,
            DXGI_FORMAT_B8G8R8A8_UNORM | DXGI_FORMAT_R16G16B16A16_FLOAT
        ) || desc.Width < 2
            || desc.Height < 2
        {
            return None;
        }
        let staging_matches = self.staging.as_ref().is_some_and(|(w, h, format, _)| {
            *w == desc.Width && *h == desc.Height && *format == desc.Format
        });
        if !staging_matches {
            let staging_desc = D3D11_TEXTURE2D_DESC {
                Width: desc.Width,
                Height: desc.Height,
                MipLevels: 1,
                ArraySize: 1,
                Format: desc.Format,
                SampleDesc: DXGI_SAMPLE_DESC {
                    Count: 1,
                    Quality: 0,
                },
                Usage: D3D11_USAGE_STAGING,
                BindFlags: 0,
                CPUAccessFlags: D3D11_CPU_ACCESS_READ.0 as u32,
                MiscFlags: 0,
            };
            let mut staging: Option<ID3D11Texture2D> = None;
            unsafe {
                self.device
                    .CreateTexture2D(&staging_desc, None, Some(&mut staging))
                    .ok()?;
            }
            let staging = staging?;
            self.staging = Some((desc.Width, desc.Height, desc.Format, staging));
        }
        let staging = self.staging.as_ref()?.3.clone();
        unsafe {
            self.context.CopyResource(&staging, &texture);
        }
        let mut mapped = D3D11_MAPPED_SUBRESOURCE::default();
        unsafe {
            self.context
                .Map(&staging, 0, D3D11_MAP_READ, 0, Some(&mut mapped))
                .ok()?;
        }
        let result = if mapped.pData.is_null() || mapped.RowPitch == 0 {
            None
        } else {
            (|| {
                let stride = mapped.RowPitch as usize;
                let fp16 = desc.Format == DXGI_FORMAT_R16G16B16A16_FLOAT;
                let row_bytes = desc.Width as usize * if fp16 { 8 } else { 4 };
                let needed = (desc.Height as usize - 1)
                    .checked_mul(stride)?
                    .checked_add(row_bytes)?;
                let src =
                    unsafe { std::slice::from_raw_parts(mapped.pData as *const u8, needed) };
                if fp16 {
                    convert_hdr_frame(
                        src,
                        desc.Width,
                        desc.Height,
                        stride,
                        bounds,
                        self.sdr_white_scale,
                    )
                } else {
                    let (dw, dh) = fit_pixels(desc.Width, desc.Height, bounds)?;
                    convert_frame(src, desc.Width, desc.Height, stride, (dw, dh))
                }
            })()
        };
        unsafe {
            self.context.Unmap(&staging, 0);
        }
        result
    }
}

/// Preferred modern capture for a restored Chromium/Electron window.
/// WGC reads the composited window (capturing hardware video), with the PrintWindow path kept
/// as portable fallback for systems where WGC is unavailable.
pub fn capture_window_modern_fit(hwnd_id: isize, bounds: (u32, u32)) -> Option<IconBitmap> {
    if let Some(mut capture) = WgcWindowCapture::new(hwnd_id) {
        if let Some(bitmap) = capture.capture(bounds) {
            return Some(bitmap);
        }
    }
    capture_window_print_fit(hwnd_id, bounds)
}

struct MinimizedPlacementGuard {
    hwnd: HWND,
    placement: WINDOWPLACEMENT,
    restore: bool,
}

impl Drop for MinimizedPlacementGuard {
    fn drop(&mut self) {
        if self.restore {
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::SetWindowPlacement(
                    self.hwnd,
                    &self.placement,
                );
            }
        }
    }
}

/// PR28 / fork v1.8.3 cold capture for an already-minimized Stage Wall card.
/// Briefly restores the window without activation beneath the topmost cockpit, lays it out at
/// the card aspect, asks it to paint via `PrintWindow`, then restores its exact minimized
/// placement. Not a live preview and never called by Dock hover.
pub fn capture_minimized_window_preview(hwnd_id: isize, target_aspect: f32) -> Option<IconBitmap> {
    use windows::Win32::UI::HiDpi::GetDpiForWindow;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, GWL_EXSTYLE, SetWindowPos, ShowWindow,
        SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, SW_SHOWMINIMIZED, SW_SHOWMINNOACTIVE,
        SW_SHOWNOACTIVATE, WS_EX_TOPMOST,
    };
    if hwnd_id == 0 {
        return None;
    }
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if hwnd.0.is_null()
            || !IsWindow(Some(hwnd)).as_bool()
            || !IsWindowVisible(hwnd).as_bool()
            || !IsIconic(hwnd).as_bool()
            || IsHungAppWindow(hwnd).as_bool()
        {
            return None;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return None;
        }
        // A topmost target could rise above the Stage Wall during its brief restore.
        if (GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0 {
            return None;
        }
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(hwnd, &mut placement).is_err()
            || (placement.showCmd != SW_SHOWMINIMIZED.0 as u32
                && placement.showCmd != SW_SHOWMINNOACTIVE.0 as u32)
        {
            return None;
        }
        let mut guard = MinimizedPlacementGuard {
            hwnd,
            placement,
            restore: true,
        };
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        if IsIconic(hwnd).as_bool() {
            return None;
        }
        let normal_w = placement.rcNormalPosition.right - placement.rcNormalPosition.left;
        if target_aspect.is_finite() && (0.35..=5.0).contains(&target_aspect) && normal_w >= 160 {
            let dpi = GetDpiForWindow(hwnd);
            let dpi_scale: f32 = if dpi >= 96 { dpi as f32 / 96.0 } else { 1.0 };
            let desired_w = ((1200.0 * dpi_scale).round() as i32).max(normal_w);
            let width = desired_w.clamp(640, 2600);
            let mut height = ((width as f32) / target_aspect).round() as i32;
            let mut resized_width = width;
            if height > 2400 {
                height = 2400;
                resized_width = ((height as f32) * target_aspect).round() as i32;
            } else if height < 320 {
                height = 320;
                resized_width = ((height as f32) * target_aspect).round() as i32;
            }
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                resized_width,
                height,
                SWP_NOMOVE | SWP_NOZORDER | SWP_NOACTIVATE,
            );
            // Let Electron/Chromium reflow to the card-like size before the first paint.
            std::thread::sleep(Duration::from_millis(240));
        }
        let mut wgc = WgcWindowCapture::new(hwnd_id);
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(100));
            if GetForegroundWindow() == hwnd {
                // The user took over while it was briefly visible; never yank it back.
                guard.restore = false;
                return None;
            }
            // WGC reads the composited window (hardware video works; HDR is tone-mapped to
            // SDR). PrintWindow is kept only as a fallback for older/unavailable WGC.
            if let Some(bmp) = wgc
                .as_mut()
                .and_then(|capture| capture.capture((PREVIEW_MAX_WIDTH, PREVIEW_MAX_HEIGHT)))
            {
                return Some(bmp);
            }
            if let Some(bmp) = capture_window_print(hwnd_id) {
                return Some(bmp);
            }
            if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
                guard.restore = false;
                return None;
            }
        }
        None
    }
}

#[derive(Clone, Copy)]
struct OffscreenPreview {
    original: WINDOWPLACEMENT,
    original_exstyle: isize,
    pid: u32,
    process_start_time: u64,
    slot: usize,
}

/// How a live hidden-preview lease currently relates to the real window. Exit handling
/// branches on this instead of a single "still valid" boolean so only a confirmed user
/// takeover is forgotten without re-minimizing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseHealth {
    /// Window is still in our verified hidden-restored state.
    Healthy,
    /// No local lease exists for this window.
    NoLease,
    /// The user brought the target to the foreground: clear our style, never minimize.
    UserTakeover,
    /// Window handle is no longer a window.
    WindowGone,
    /// Window now belongs to another process or a new process instance (PID reuse).
    ProcessReplaced,
    /// The crash guard (or its shared lease table) is unavailable.
    GuardUnavailable,
    /// `GetWindowPlacement` failed.
    PlacementUnreadable,
    /// Hidden layered/alpha-0 state was lost, or the window was minimized underneath us.
    HiddenStateLost,
    /// The window's normal restore rectangle changed without a user takeover (e.g. resize).
    NormalRectChanged,
}

/// What release should do for a lease in a given health state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LeaseAction {
    Keep,
    ForgetOnly,
    Drop,
    Restore,
}

impl LeaseHealth {
    pub fn action(self) -> LeaseAction {
        match self {
            LeaseHealth::Healthy => LeaseAction::Keep,
            LeaseHealth::UserTakeover => LeaseAction::ForgetOnly,
            LeaseHealth::NoLease | LeaseHealth::WindowGone | LeaseHealth::ProcessReplaced => {
                LeaseAction::Drop
            }
            LeaseHealth::GuardUnavailable
            | LeaseHealth::PlacementUnreadable
            | LeaseHealth::HiddenStateLost
            | LeaseHealth::NormalRectChanged => LeaseAction::Restore,
        }
    }
}

#[derive(Debug, Clone, Copy)]
struct LeaseProbe {
    window_alive: bool,
    same_process: bool,
    foreground: bool,
    guard_available: bool,
    placement_ok: bool,
    iconic: bool,
    hidden_style: bool,
    alpha_zero: bool,
    normal_rect_matches: bool,
}

fn classify_lease_probe(probe: LeaseProbe) -> LeaseHealth {
    if !probe.window_alive {
        return LeaseHealth::WindowGone;
    }
    if !probe.same_process {
        return LeaseHealth::ProcessReplaced;
    }
    if probe.foreground {
        return LeaseHealth::UserTakeover;
    }
    if !probe.guard_available {
        return LeaseHealth::GuardUnavailable;
    }
    if !probe.placement_ok {
        return LeaseHealth::PlacementUnreadable;
    }
    if probe.iconic || !probe.hidden_style || !probe.alpha_zero {
        return LeaseHealth::HiddenStateLost;
    }
    if !probe.normal_rect_matches {
        return LeaseHealth::NormalRectChanged;
    }
    LeaseHealth::Healthy
}

/// Minimized Chromium/Electron windows currently restored **in place but invisible**
/// (`WS_EX_LAYERED` + alpha 0) for the opt-in Dock/Stage live preview. WGC can capture
/// hardware video only while the window is on-screen; leaving it visible would flash the
/// real app on the desktop, so it stays on its original screen position at zero opacity
/// and is restored to minimized placement on release. The local map mirrors the
/// authoritative crash record in the guard's shared lease table. Kept outside the worker
/// so the UI thread can clear the layered style synchronously before focusing, minimizing
/// or closing the window.
static OFFSCREEN_PREVIEWS: std::sync::LazyLock<
    Mutex<std::collections::HashMap<isize, OffscreenPreview>>,
> = std::sync::LazyLock::new(Default::default);

/// Serialises every lease state transition (begin/restore/forget/drop) across the worker
/// and UI threads so the local mirror, shared slot and window state never disagree.
static LEASE_OP: Mutex<()> = Mutex::new(());

fn lock_lease_op() -> std::sync::MutexGuard<'static, ()> {
    LEASE_OP.lock().unwrap_or_else(|err| err.into_inner())
}

fn lease_entry(hwnd_id: isize) -> Option<OffscreenPreview> {
    OFFSCREEN_PREVIEWS
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .get(&hwnd_id)
        .copied()
}

fn probe_lease(hwnd_id: isize, entry: &OffscreenPreview) -> LeaseProbe {
    use windows::Win32::Foundation::COLORREF;
    use windows::Win32::UI::WindowsAndMessaging::{
        GetLayeredWindowAttributes, GetWindowLongPtrW, GWL_EXSTYLE,
        LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, WS_EX_LAYERED, WS_EX_TRANSPARENT,
    };
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        let window_alive = IsWindow(Some(hwnd)).as_bool();
        let current_pid = if window_alive {
            crate::windows::window_process_id(hwnd_id)
        } else {
            0
        };
        let same_process = window_alive
            && current_pid != 0
            && current_pid == entry.pid
            && macdesk_preview_lease::recovery::process_start_time(current_pid)
                == Some(entry.process_start_time);
        let foreground = window_alive && crate::windows::is_window_foreground(hwnd_id);
        let guard_available = crate::preview_lease::store_available();
        let mut placement = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        let placement_ok = window_alive && GetWindowPlacement(hwnd, &mut placement).is_ok();
        let iconic = window_alive && IsIconic(hwnd).as_bool();
        let style = if window_alive {
            GetWindowLongPtrW(hwnd, GWL_EXSTYLE)
        } else {
            0
        };
        let hidden_bits = (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize;
        let hidden_style = style & hidden_bits == hidden_bits;
        let mut key = COLORREF(0);
        let mut alpha = 0u8;
        let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
        let alpha_zero = window_alive
            && GetLayeredWindowAttributes(hwnd, Some(&mut key), Some(&mut alpha), Some(&mut flags))
                .is_ok()
            && flags.0 & LWA_ALPHA.0 != 0
            && alpha == 0;
        let normal_rect_matches = placement_ok
            && placement.rcNormalPosition.left == entry.original.rcNormalPosition.left
            && placement.rcNormalPosition.top == entry.original.rcNormalPosition.top
            && placement.rcNormalPosition.right == entry.original.rcNormalPosition.right
            && placement.rcNormalPosition.bottom == entry.original.rcNormalPosition.bottom;
        LeaseProbe {
            window_alive,
            same_process,
            foreground,
            guard_available,
            placement_ok,
            iconic,
            hidden_style,
            alpha_zero,
            normal_rect_matches,
        }
    }
}

fn health_locked(hwnd_id: isize, entry: &OffscreenPreview) -> LeaseHealth {
    classify_lease_probe(probe_lease(hwnd_id, entry))
}

fn clear_local_and_shared(hwnd_id: isize, entry: &OffscreenPreview) {
    crate::preview_lease::clear_lease(entry.slot, hwnd_id);
    OFFSCREEN_PREVIEWS
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .remove(&hwnd_id);
}

unsafe fn wait_until_iconic(hwnd: HWND) -> bool {
    let deadline = std::time::Instant::now() + Duration::from_millis(120);
    loop {
        if unsafe { IsIconic(hwnd) }.as_bool() {
            return true;
        }
        if std::time::Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// Confirmed user takeover: clear only our extended style, never minimize or move.
/// Caller holds `LEASE_OP` and has already verified window identity.
unsafe fn forget_only_locked(hwnd_id: isize, entry: &OffscreenPreview) -> bool {
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if !macdesk_preview_lease::recovery::set_exstyle_verified(hwnd, entry.original_exstyle) {
            return false;
        }
        clear_local_and_shared(hwnd_id, entry);
        true
    }
}

/// Restores the original minimized placement first, verifies `IsIconic`, then restores and
/// verifies the original extended style. The lease is cleared only after both succeed; on
/// failure it is kept (both locally and in the shared table) so callers can retry.
unsafe fn restore_entry_locked(hwnd_id: isize, entry: &OffscreenPreview) -> bool {
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if !IsWindow(Some(hwnd)).as_bool() {
            clear_local_and_shared(hwnd_id, entry);
            return true;
        }
        let current_pid = crate::windows::window_process_id(hwnd_id);
        if current_pid == 0
            || current_pid != entry.pid
            || macdesk_preview_lease::recovery::process_start_time(current_pid)
                != Some(entry.process_start_time)
        {
            clear_local_and_shared(hwnd_id, entry);
            return true;
        }
        if crate::windows::is_window_foreground(hwnd_id) {
            return forget_only_locked(hwnd_id, entry);
        }
        if SetWindowPlacement(hwnd, &entry.original).is_err() || !wait_until_iconic(hwnd) {
            return false;
        }
        if !macdesk_preview_lease::recovery::set_exstyle_verified(hwnd, entry.original_exstyle) {
            return false;
        }
        clear_local_and_shared(hwnd_id, entry);
        true
    }
}

/// Forget entry point: only a currently-confirmed user takeover skips minimizing; if the
/// window is no longer foreground, fall back to the verified minimized restore.
unsafe fn forget_entry_locked(hwnd_id: isize, entry: &OffscreenPreview) -> bool {
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if !IsWindow(Some(hwnd)).as_bool() {
            clear_local_and_shared(hwnd_id, entry);
            return true;
        }
        let current_pid = crate::windows::window_process_id(hwnd_id);
        if current_pid == 0
            || current_pid != entry.pid
            || macdesk_preview_lease::recovery::process_start_time(current_pid)
                != Some(entry.process_start_time)
        {
            clear_local_and_shared(hwnd_id, entry);
            return true;
        }
        if !crate::windows::is_window_foreground(hwnd_id) {
            return restore_entry_locked(hwnd_id, entry);
        }
        forget_only_locked(hwnd_id, entry)
    }
}

/// Test-only/isolated-run harness: installs an in-process lease table when the real crash
/// guard is intentionally skipped (`--smoke-test` / `--bench-dock`). Not crash-safe and
/// never used by a normal production launch.
pub fn install_test_lease_harness() -> bool {
    crate::preview_lease::install_test_harness()
}

/// Selects the MacDesk data directory used for the durable lease mirror. Must be called
/// before the first preview lease is published.
pub fn set_preview_lease_data_dir(path: &Path) {
    crate::preview_lease::set_data_dir(path);
}

/// Startup sweep for leases left on disk by a previous MacDesk/guard lifetime (both killed
/// together, power loss, or a guard that never started). Restores only windows whose
/// identity, recorded placement and hidden signature still match; never touches others.
pub fn recover_persisted_previews() -> macdesk_preview_lease::persist::RecoverySummary {
    crate::preview_lease::recover_persisted_previews()
}

/// Chromium/Electron apps that keep rendering a composited surface while restored hidden.
pub fn supports_live_minimized_preview(exe_path: &str) -> bool {
    let exe = exe_path.trim().to_ascii_lowercase();
    [
        "chrome.exe",
        "msedge.exe",
        "brave.exe",
        "opera.exe",
        "vivaldi.exe",
        "chromium.exe",
        "discord.exe",
        "discorddevelopment.exe",
        "discordptb.exe",
        "discordcanary.exe",
    ]
    .iter()
    .any(|name| exe.ends_with(name))
}

/// Restores one minimized Chromium/Electron window in place with zero layered opacity so WGC
/// can capture live video for the opt-in Dock preview without showing the window on the
/// user's desktop. Never touches windows that already use a layered style.
/// Only ever called when `dock.experimental_live_minimized` is enabled and that app's Dock
/// preview is actually open.
pub fn begin_offscreen_preview(hwnd_id: isize, pid: u32) -> bool {
    use windows::Win32::UI::WindowsAndMessaging::{
        GetWindowLongPtrW, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPlacement,
        GWL_EXSTYLE, LWA_ALPHA, SW_SHOWMINIMIZED, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE,
        WS_EX_LAYERED, WS_EX_TOPMOST, WS_EX_TRANSPARENT,
    };
    use windows::Win32::Foundation::COLORREF;
    let _op = lock_lease_op();
    // Fail closed: never restore a minimized window on-screen without a live crash guard
    // holding its lease in the shared table.
    if !crate::preview_lease::store_available() {
        return false;
    }
    if lease_entry(hwnd_id).is_some() {
        return false;
    }
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if pid == 0
            || !crate::windows::window_belongs_to_process(hwnd_id, pid)
            || !IsWindowVisible(hwnd).as_bool()
            || !IsIconic(hwnd).as_bool()
            || IsHungAppWindow(hwnd).as_bool()
            || GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize != 0
        {
            return false;
        }
        let mut cloaked = 0u32;
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut c_void,
            size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
        {
            return false;
        }
        let original_exstyle = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        // Do not overwrite another application's own layered opacity.
        if original_exstyle & WS_EX_LAYERED.0 as isize != 0 {
            return false;
        }
        let mut original = WINDOWPLACEMENT {
            length: size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(hwnd, &mut original).is_err()
            || (original.showCmd != SW_SHOWMINIMIZED.0 as u32
                && original.showCmd != SW_SHOWMINNOACTIVE.0 as u32)
        {
            return false;
        }
        let Some(process_start_time) =
            macdesk_preview_lease::recovery::process_start_time(pid)
        else {
            return false;
        };
        // Record the lease in the guard-visible shared table BEFORE mutating the target
        // window. Any later crash (including mid-mutation) leaves a recoverable record.
        let Some(slot) = crate::preview_lease::publish_lease(
            hwnd_id,
            pid,
            process_start_time,
            &original,
            original_exstyle,
        ) else {
            return false;
        };
        let entry = OffscreenPreview {
            original,
            original_exstyle,
            pid,
            process_start_time,
            slot,
        };
        let rollback_or_retain = |hwnd: HWND| -> bool {
            // Failure after the lease was published: try to put the window back exactly
            // as it was. If that cannot be verified, retain the lease for a later retry
            // (and for the guard) instead of silently leaving the window half-mutated.
            let restored = SetWindowPlacement(hwnd, &original).is_ok()
                && wait_until_iconic(hwnd)
                && macdesk_preview_lease::recovery::set_exstyle_verified(hwnd, original_exstyle);
            if !restored {
                OFFSCREEN_PREVIEWS
                    .lock()
                    .unwrap_or_else(|err| err.into_inner())
                    .insert(hwnd_id, entry);
            } else {
                crate::preview_lease::clear_lease(slot, hwnd_id);
            }
            false
        };
        // Make the window fully transparent while it is still minimized, before restoring it.
        SetWindowLongPtrW(
            hwnd,
            GWL_EXSTYLE,
            original_exstyle | WS_EX_LAYERED.0 as isize | WS_EX_TRANSPARENT.0 as isize,
        );
        let hidden_style = WS_EX_LAYERED.0 as isize | WS_EX_TRANSPARENT.0 as isize;
        if GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & hidden_style != hidden_style {
            return rollback_or_retain(hwnd);
        }
        if SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA).is_err() {
            return rollback_or_retain(hwnd);
        }
        let mut placement = original;
        placement.showCmd = SW_SHOWNOACTIVATE.0 as u32;
        placement.flags.0 = 0;
        if SetWindowPlacement(hwnd, &placement).is_err() || IsIconic(hwnd).as_bool() {
            return rollback_or_retain(hwnd);
        }
        // WGC cannot capture hardware video from an off-screen window. The restored window
        // must overlap the desktop, but alpha 0 keeps it invisible to the user.
        let mut actual = RECT::default();
        if GetWindowRect(hwnd, &mut actual).is_err()
            || actual.right <= GetSystemMetrics(SM_XVIRTUALSCREEN)
            || actual.left >= GetSystemMetrics(SM_XVIRTUALSCREEN) + GetSystemMetrics(SM_CXVIRTUALSCREEN)
            || actual.bottom <= GetSystemMetrics(SM_YVIRTUALSCREEN)
            || actual.top >= GetSystemMetrics(SM_YVIRTUALSCREEN) + GetSystemMetrics(SM_CYVIRTUALSCREEN)
            || crate::windows::is_window_foreground(hwnd_id)
        {
            return rollback_or_retain(hwnd);
        }
        // The guard could have exited between publishing and now; re-check before keeping
        // the window on-screen at alpha 0.
        if !crate::preview_lease::store_available() {
            return rollback_or_retain(hwnd);
        }
        OFFSCREEN_PREVIEWS
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(hwnd_id, entry);
        true
    }
}

pub fn offscreen_preview_active(hwnd_id: isize) -> bool {
    OFFSCREEN_PREVIEWS
        .lock()
        .map_or(false, |active| active.contains_key(&hwnd_id))
}

/// Reports the explicit health of a lease so callers can distinguish a confirmed user
/// takeover (forget style only) from owner stops, state drift and guard loss (restore the
/// original minimized placement).
pub fn offscreen_preview_health(hwnd_id: isize) -> LeaseHealth {
    let _op = lock_lease_op();
    let Some(entry) = lease_entry(hwnd_id) else {
        return LeaseHealth::NoLease;
    };
    health_locked(hwnd_id, &entry)
}

pub fn offscreen_preview_still_valid(hwnd_id: isize, pid: u32) -> bool {
    let _op = lock_lease_op();
    let Some(entry) = lease_entry(hwnd_id) else {
        return false;
    };
    if entry.pid != pid {
        return false;
    }
    health_locked(hwnd_id, &entry) == LeaseHealth::Healthy
}

/// Restores the saved minimized placement and style, verified. Returns `true` once no lease
/// remains (already restored, dropped because the window/process is gone, or just restored);
/// returns `false` only when a lease had to be kept after a failed restore for retry.
/// Idempotent: repeated calls without a lease return `true` and touch nothing.
pub fn restore_offscreen_preview(hwnd_id: isize) -> bool {
    let _op = lock_lease_op();
    let Some(entry) = lease_entry(hwnd_id) else {
        return true;
    };
    unsafe { restore_entry_locked(hwnd_id, &entry) }
}

/// Drops the lease without restoring minimized placement only after re-confirming that the
/// user took the target over (foreground). Any other state falls back to a full verified
/// restore. Returns `true` once no lease remains, `false` if clearing the style failed and
/// the lease was retained for retry.
pub fn forget_offscreen_preview(hwnd_id: isize) -> bool {
    let _op = lock_lease_op();
    let Some(entry) = lease_entry(hwnd_id) else {
        return true;
    };
    unsafe { forget_entry_locked(hwnd_id, &entry) }
}

/// One release attempt chosen from the current lease health: owner stop / state drift /
/// guard loss restore minimized; confirmed user takeover only clears our style; destroyed
/// or reused handles drop the record without touching the window.
pub fn release_offscreen_preview(hwnd_id: isize) -> bool {
    let _op = lock_lease_op();
    let Some(entry) = lease_entry(hwnd_id) else {
        return true;
    };
    match health_locked(hwnd_id, &entry).action() {
        LeaseAction::Keep | LeaseAction::Restore => unsafe { restore_entry_locked(hwnd_id, &entry) },
        LeaseAction::ForgetOnly => unsafe { forget_entry_locked(hwnd_id, &entry) },
        LeaseAction::Drop => {
            clear_local_and_shared(hwnd_id, &entry);
            true
        }
    }
}

/// Releases a lease with bounded backoff retries (10, 20, 40, 80, 160, 320 ms). A failed
/// restore/forget keeps the lease locally and in the shared table for the next retry and,
/// ultimately, for the guard's crash/clean-exit drain.
pub fn settle_offscreen_preview(hwnd_id: isize) -> bool {
    const RETRY_DELAYS_MS: [u64; 6] = [10, 20, 40, 80, 160, 320];
    if release_offscreen_preview(hwnd_id) {
        return true;
    }
    for delay in RETRY_DELAYS_MS {
        std::thread::sleep(Duration::from_millis(delay));
        if release_offscreen_preview(hwnd_id) {
            return true;
        }
    }
    !offscreen_preview_active(hwnd_id)
}

/// Best-effort synchronous cleanup of every remaining lease (worker shutdown/config off).
pub fn restore_all_offscreen_previews() {
    let hwnds: Vec<isize> = OFFSCREEN_PREVIEWS
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .keys()
        .copied()
        .collect();
    for hwnd_id in hwnds {
        settle_offscreen_preview(hwnd_id);
    }
}

#[cfg(test)]
fn drop_local_mirror_without_restoring(hwnd_id: isize) -> bool {
    OFFSCREEN_PREVIEWS
        .lock()
        .unwrap_or_else(|err| err.into_inner())
        .remove(&hwnd_id)
        .is_some()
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
                            let cover_visible = unsafe {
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
        let source_eligible = covered_source(cover, hwnd, pid, original, auto);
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

/// Returns the raw window rect; kept private helper for callers that need it.
#[allow(dead_code)]
pub fn window_hwnd(hwnd_id: isize) -> HWND {
    hwnd_from_isize(hwnd_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn f16_decoder_matches_ieee_half_examples() {
        assert_eq!(f16_to_f32(0x3c00), 1.0);
        assert_eq!(f16_to_f32(0x4300), 3.5);
        assert!((f16_to_f32(0x3770) - 0.46484375).abs() < 1e-6);
        assert_eq!(f16_to_f32(0x0000), 0.0);
    }

    #[test]
    fn discord_channels_share_live_minimized_preview_support() {
        for exe in [
            r"C:\Apps\Discord.exe",
            r"C:\Apps\DiscordDevelopment.exe",
            r"C:\Apps\DiscordPTB.exe",
            r"C:\Apps\DiscordCanary.exe",
        ] {
            assert!(
                supports_live_minimized_preview(exe),
                "all Discord channels must share the opt-in live preview path: {exe}"
            );
        }
        assert!(!supports_live_minimized_preview(r"C:\Apps\DiscordHelper.exe"));
    }

    #[test]
    fn scrgb_tone_map_restores_sdr_colors_and_rolls_off_hdr_highlights() {
        // Known SDR window colors captured as scRGB FP16 on a 280-nit SDR-white
        // (3.5x) HDR output: the tone mapper must return the original sRGB values.
        let white = tone_map_scrgb_channel(3.5, 3.5);
        assert!((252..=254).contains(&white), "SDR white -> {white}");
        let blue_sdr = [
            linear_to_srgb_u8(0.009_721),
            linear_to_srgb_u8(0.102_242),
            linear_to_srgb_u8(0.401_978),
        ];
        let blue_mapped = [
            tone_map_scrgb_channel(0.033_996_58, 3.5),
            tone_map_scrgb_channel(0.357_666_02, 3.5),
            tone_map_scrgb_channel(1.406_25, 3.5),
        ];
        for (actual, expected) in blue_mapped.into_iter().zip(blue_sdr) {
            assert!((actual as i32 - expected as i32).abs() <= 1, "{actual} vs {expected}");
        }
        // HDR headroom above SDR white compresses towards white instead of clipping
        // at the 8-bit pool boundary.
        let highlight = tone_map_scrgb_channel(3.5 * 4.0, 3.5);
        assert!(highlight >= 254);
        assert_eq!(tone_map_scrgb_channel(f32::NAN, 3.5), 0);
    }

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

    static LEASE_TEST_LOCK: Mutex<()> = Mutex::new(());

    fn lock_lease_tests() -> std::sync::MutexGuard<'static, ()> {
        LEASE_TEST_LOCK.lock().unwrap_or_else(|err| err.into_inner())
    }

    fn ensure_test_store() {
        assert!(
            install_test_lease_harness(),
            "in-process preview lease harness must install"
        );
    }

    static LEASE_DIR_SEQ: std::sync::atomic::AtomicU32 = std::sync::atomic::AtomicU32::new(0);

    /// Isolated data directory for one lease test (serialized by `LEASE_TEST_LOCK`).
    struct LeaseDataDir(std::path::PathBuf);

    impl LeaseDataDir {
        fn new(label: &str) -> Self {
            let dir = std::env::temp_dir().join(format!(
                "macdesk-preview-lease-test-{label}-{}-{}",
                std::process::id(),
                LEASE_DIR_SEQ.fetch_add(1, Ordering::Relaxed)
            ));
            let _ = std::fs::remove_dir_all(&dir);
            std::fs::create_dir_all(&dir).expect("create test lease data dir");
            crate::preview_lease::set_data_dir(&dir);
            Self(dir)
        }

        fn path(&self) -> &std::path::Path {
            &self.0
        }
    }

    impl Drop for LeaseDataDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    struct LeaseFixture {
        hwnd: HWND,
        keeper: HWND,
    }

    impl LeaseFixture {
        fn new(title: &str) -> Self {
            use windows::Win32::UI::WindowsAndMessaging::{
                CreateWindowExW, GetForegroundWindow, SetForegroundWindow, ShowWindow,
                SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, WINDOW_EX_STYLE, WS_POPUP, WS_VISIBLE,
            };
            let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
            let make = |text: &str, x: i32, y: i32, w: i32, h: i32| {
                let text: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
                unsafe {
                    CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        windows::core::PCWSTR(class.as_ptr()),
                        windows::core::PCWSTR(text.as_ptr()),
                        WS_POPUP | WS_VISIBLE,
                        x,
                        y,
                        w,
                        h,
                        None,
                        None,
                        None,
                        None,
                    )
                    .expect("create lease fixture window")
                }
            };
            let keeper = make("lease fixture keeper", 40, 40, 240, 140);
            let hwnd = make(title, 140, 140, 360, 220);
            unsafe {
                let _ = ShowWindow(keeper, SW_SHOWNOACTIVATE);
                let _ = SetForegroundWindow(keeper);
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
            }
            let deadline = std::time::Instant::now() + Duration::from_secs(2);
            while !unsafe { IsIconic(hwnd).as_bool() } && std::time::Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(unsafe { IsIconic(hwnd).as_bool() }, "fixture must minimize");
            unsafe {
                if GetForegroundWindow() == hwnd {
                    let _ = SetForegroundWindow(keeper);
                }
                assert_ne!(GetForegroundWindow(), hwnd, "fixture must not be foreground");
            }
            Self { hwnd, keeper }
        }

        fn id(&self) -> isize {
            self.hwnd.0 as isize
        }

        fn original_exstyle(&self) -> isize {
            use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, GWL_EXSTYLE};
            unsafe { GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) }
        }
    }

    impl Drop for LeaseFixture {
        fn drop(&mut self) {
            unsafe {
                let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(self.hwnd);
                let _ = windows::Win32::UI::WindowsAndMessaging::DestroyWindow(self.keeper);
            }
        }
    }

    fn hidden_exstyle_bits() -> isize {
        use windows::Win32::UI::WindowsAndMessaging::{WS_EX_LAYERED, WS_EX_TRANSPARENT};
        (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize
    }

    #[test]
    fn lease_health_classification_is_explicit_and_fail_safe() {
        let healthy = LeaseProbe {
            window_alive: true,
            same_process: true,
            foreground: false,
            guard_available: true,
            placement_ok: true,
            iconic: false,
            hidden_style: true,
            alpha_zero: true,
            normal_rect_matches: true,
        };
        assert_eq!(classify_lease_probe(healthy), LeaseHealth::Healthy);
        assert_eq!(LeaseHealth::Healthy.action(), LeaseAction::Keep);

        let with = |f: fn(&mut LeaseProbe)| {
            let mut probe = healthy;
            f(&mut probe);
            classify_lease_probe(probe)
        };
        // Only a confirmed foreground takeover may forget without minimizing.
        let takeover = with(|p| p.foreground = true);
        assert_eq!(takeover, LeaseHealth::UserTakeover);
        assert_eq!(takeover.action(), LeaseAction::ForgetOnly);

        // Gone/reused targets drop the record without touching the window.
        for probe in [
            with(|p| p.window_alive = false),
            with(|p| p.same_process = false),
        ] {
            assert!(matches!(
                probe,
                LeaseHealth::WindowGone | LeaseHealth::ProcessReplaced
            ));
            assert_eq!(probe.action(), LeaseAction::Drop);
        }
        assert_eq!(LeaseHealth::NoLease.action(), LeaseAction::Drop);

        // Every other failure must try restoring the original minimized state.
        for health in [
            with(|p| p.guard_available = false),
            with(|p| p.placement_ok = false),
            with(|p| p.iconic = true),
            with(|p| p.hidden_style = false),
            with(|p| p.alpha_zero = false),
            with(|p| p.normal_rect_matches = false),
        ] {
            assert_eq!(health.action(), LeaseAction::Restore, "{health:?}");
        }
        assert_eq!(
            with(|p| p.guard_available = false),
            LeaseHealth::GuardUnavailable
        );
        assert_eq!(with(|p| p.iconic = true), LeaseHealth::HiddenStateLost);
        assert_eq!(
            with(|p| p.normal_rect_matches = false),
            LeaseHealth::NormalRectChanged
        );
    }

    #[test]
    fn begin_fails_closed_when_no_guard_backed_store_is_ready() {
        let _serial = lock_lease_tests();
        crate::preview_lease::uninstall_for_test();
        let fixture = LeaseFixture::new("macdesk no-guard lease fixture");
        let id = fixture.id();
        let original_exstyle = fixture.original_exstyle();
        assert!(!begin_offscreen_preview(id, std::process::id()));
        assert!(unsafe { IsIconic(fixture.hwnd).as_bool() }, "window must stay minimized");
        assert_eq!(fixture.original_exstyle(), original_exstyle);
        assert!(!offscreen_preview_active(id));
    }

    #[test]
    fn lease_begin_publishes_shared_slot_and_owner_restore_clears_it() {
        let _serial = lock_lease_tests();
        ensure_test_store();
        let lease_dir = LeaseDataDir::new("owner-restore");
        let fixture = LeaseFixture::new("macdesk lease restore fixture");
        let id = fixture.id();
        let original_exstyle = fixture.original_exstyle();
        assert_eq!(original_exstyle & hidden_exstyle_bits(), 0);
        assert!(begin_offscreen_preview(id, std::process::id()));
        assert!(offscreen_preview_active(id));
        assert_eq!(offscreen_preview_health(id), LeaseHealth::Healthy);
        assert!(!unsafe { IsIconic(fixture.hwnd).as_bool() });
        assert_eq!(
            fixture.original_exstyle() & hidden_exstyle_bits(),
            hidden_exstyle_bits()
        );
        crate::preview_lease::with_store_for_test(|store| {
            let active: Vec<_> = store.active_slots().collect();
            assert_eq!(active.len(), 1);
            assert_eq!(active[0].1.hwnd, id as usize as u64);
            assert_eq!(active[0].1.pid, std::process::id());
        })
        .expect("shared store installed");

        let lease_path = macdesk_preview_lease::persist::lease_file(lease_dir.path());
        let persisted: serde_json::Value =
            serde_json::from_slice(&std::fs::read(&lease_path).expect(
                "durable lease must be flushed to the data directory before restoring the window",
            ))
            .expect("valid persisted lease JSON");
        assert_eq!(persisted["version"], 1);
        let leases = persisted["leases"].as_array().expect("leases array");
        assert_eq!(leases.len(), 1);
        assert_eq!(leases[0]["hwnd"].as_u64(), Some(id as usize as u64));
        assert_eq!(
            leases[0]["pid"].as_u64(),
            Some(std::process::id() as u64)
        );
        assert!(leases[0]["processStartTime"].as_u64().unwrap_or(0) > 0);
        assert_eq!(
            leases[0]["originalExstyle"].as_i64(),
            Some(original_exstyle as i64)
        );
        assert_eq!(leases[0]["placement"]["length"].as_u64(), Some(44));
        assert!(leases[0]["placement"]["normalPosition"]["right"].is_i64());

        assert!(settle_offscreen_preview(id));
        assert!(unsafe { IsIconic(fixture.hwnd).as_bool() }, "owner stop must minimize");
        assert_eq!(fixture.original_exstyle(), original_exstyle);
        assert!(!offscreen_preview_active(id));
        assert_eq!(offscreen_preview_health(id), LeaseHealth::NoLease);
        assert!(
            !lease_path.exists(),
            "verified owner restore must remove the durable lease"
        );
        crate::preview_lease::with_store_for_test(|store| {
            assert_eq!(store.active_slots().count(), 0);
        })
        .expect("shared store installed");

        // Repeated restore is idempotent and does not touch anything without a lease.
        assert!(restore_offscreen_preview(id));
        assert!(restore_offscreen_preview(id));
    }

    #[test]
    fn crash_recovery_after_local_mirror_loss_uses_shared_table() {
        let _serial = lock_lease_tests();
        ensure_test_store();
        let lease_dir = LeaseDataDir::new("shared-table");
        let fixture = LeaseFixture::new("macdesk crash recovery fixture");
        let id = fixture.id();
        let original_exstyle = fixture.original_exstyle();
        assert!(begin_offscreen_preview(id, std::process::id()));
        assert!(drop_local_mirror_without_restoring(id));
        assert!(!offscreen_preview_active(id));
        assert!(!unsafe { IsIconic(fixture.hwnd).as_bool() });

        crate::preview_lease::with_store_for_test(|store| {
            let lease = store.active_slots().next().expect("shared lease survives local loss");
            assert_eq!(lease.1.hwnd, id as usize as u64);
            assert_eq!(
                macdesk_preview_lease::recovery::drain_preview_leases(
                    store,
                    Duration::from_millis(500)
                ),
                1
            );
            assert_eq!(store.active_slots().count(), 0);
        })
        .expect("shared store installed");
        assert!(unsafe { IsIconic(fixture.hwnd).as_bool() }, "guard routine must minimize");
        assert_eq!(fixture.original_exstyle(), original_exstyle);

        // The guard restored from shared memory; the durable copy is now stale and the
        // next launch sweep drops it without touching the already-repaired window.
        let lease_path = macdesk_preview_lease::persist::lease_file(lease_dir.path());
        assert!(lease_path.exists(), "guard-side drain does not own the disk mirror");
        let summary = recover_persisted_previews();
        assert_eq!(summary.restored, 0);
        assert_eq!(summary.dropped, 1);
        assert_eq!(summary.pending, 0);
        assert!(!lease_path.exists(), "startup sweep removes the stale record");
        assert!(unsafe { IsIconic(fixture.hwnd).as_bool() });
        assert_eq!(fixture.original_exstyle(), original_exstyle);
    }

    #[test]
    fn double_kill_recovery_sweeps_and_restores_hidden_window_from_disk() {
        let _serial = lock_lease_tests();
        ensure_test_store();
        let lease_dir = LeaseDataDir::new("double-kill");
        let fixture = LeaseFixture::new("macdesk double kill fixture");
        let id = fixture.id();
        let original_exstyle = fixture.original_exstyle();
        assert!(begin_offscreen_preview(id, std::process::id()));
        assert!(!unsafe { IsIconic(fixture.hwnd).as_bool() });

        // Both MacDesk and the guard die: the local mirror disappears and shared memory
        // is gone, but the window is still hidden on-screen and only the file remembers it.
        assert!(drop_local_mirror_without_restoring(id));
        crate::preview_lease::with_store_for_test(|store| {
            for slot in store.slots.iter_mut() {
                slot.clear_active();
            }
            assert_eq!(store.active_slots().count(), 0);
        })
        .expect("shared store installed");
        let lease_path = macdesk_preview_lease::persist::lease_file(lease_dir.path());
        assert!(lease_path.exists(), "the durable copy survives losing shared memory");
        assert!(!unsafe { IsIconic(fixture.hwnd).as_bool() });

        let summary = recover_persisted_previews();
        assert_eq!(summary.restored, 1);
        assert_eq!(summary.dropped, 0);
        assert_eq!(summary.pending, 0);
        assert!(
            unsafe { IsIconic(fixture.hwnd).as_bool() },
            "startup sweep must return the hidden window to minimized"
        );
        assert_eq!(fixture.original_exstyle(), original_exstyle);
        assert!(!lease_path.exists(), "restored record is removed from disk");
        assert!(!offscreen_preview_active(id));
    }

    #[test]
    fn confirmed_takeover_forget_clears_only_style_and_not_minimized() {
        let _serial = lock_lease_tests();
        ensure_test_store();
        let lease_dir = LeaseDataDir::new("takeover");
        let fixture = LeaseFixture::new("macdesk forget fixture");
        let id = fixture.id();
        let original_exstyle = fixture.original_exstyle();
        assert!(begin_offscreen_preview(id, std::process::id()));
        let entry = lease_entry(id).expect("lease entry");
        let _op = lock_lease_op();
        assert!(unsafe { forget_only_locked(id, &entry) });
        assert!(
            !unsafe { IsIconic(fixture.hwnd).as_bool() },
            "user takeover must not yank the window back to minimized"
        );
        assert_eq!(fixture.original_exstyle(), original_exstyle);
        assert!(!offscreen_preview_active(id));
        assert!(
            !macdesk_preview_lease::persist::lease_file(lease_dir.path()).exists(),
            "confirmed takeover forget must remove the durable lease"
        );
    }

    #[test]
    fn forget_without_foreground_takeover_falls_back_to_restore() {
        let _serial = lock_lease_tests();
        ensure_test_store();
        let lease_dir = LeaseDataDir::new("forget-fallback");
        let fixture = LeaseFixture::new("macdesk non-takeover forget fixture");
        let id = fixture.id();
        if crate::windows::is_window_foreground(id) {
            return;
        }
        let original_exstyle = fixture.original_exstyle();
        assert!(begin_offscreen_preview(id, std::process::id()));
        assert!(forget_offscreen_preview(id));
        assert!(
            unsafe { IsIconic(fixture.hwnd).as_bool() },
            "forget without confirmed takeover must restore minimized"
        );
        assert_eq!(fixture.original_exstyle(), original_exstyle);
        assert!(!offscreen_preview_active(id));
        assert!(!macdesk_preview_lease::persist::lease_file(lease_dir.path()).exists());
    }
}
