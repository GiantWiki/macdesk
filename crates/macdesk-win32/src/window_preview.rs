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
use std::time::Duration;
use windows::Win32::Foundation::{HWND, RECT};
use windows::Win32::Graphics::Dwm::{DwmGetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, GetDC, ReleaseDC,
    SelectObject, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS, HDC, ROP_CODE, SRCCOPY,
};
use windows::Win32::Storage::Xps::{PrintWindow, PRINT_WINDOW_FLAGS};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::WindowsAndMessaging::{
    GetForegroundWindow, GetSystemMetrics, GetWindowLongPtrW, GetWindowPlacement, GetWindowRect,
    IsHungAppWindow, IsIconic, IsWindow, IsWindowVisible, SetWindowPlacement, SetWindowPos,
    ShowWindow, GWL_EXSTYLE, PW_RENDERFULLCONTENT, SM_CXVIRTUALSCREEN, SM_CYVIRTUALSCREEN,
    SM_XVIRTUALSCREEN, SM_YVIRTUALSCREEN, SW_SHOWMINIMIZED, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE,
    SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOZORDER, WINDOWPLACEMENT, WS_EX_TOPMOST,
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
            Some(Self { dc: mem, bitmap, old, bits, width, height })
        }
    }

    fn pixels(&self) -> Vec<u8> {
        let len = self.width as usize * self.height as usize * 4;
        unsafe { std::slice::from_raw_parts(self.bits as *const u8, len) }.to_vec()
    }
}

impl Drop for Dib {
    fn drop(&mut self) {
        unsafe {
            SelectObject(self.dc, self.old);
            let _ = DeleteObject(self.bitmap.into());
        }
    }
}

fn scaled_size(width: u32, height: u32) -> Option<(u32, u32)> {
    if width == 0 || height == 0 {
        return None;
    }
    let scale = (PREVIEW_MAX_WIDTH as f32 / width as f32)
        .min(PREVIEW_MAX_HEIGHT as f32 / height as f32)
        .min(1.0);
    Some(((width as f32 * scale).round().max(1.0) as u32, (height as f32 * scale).round().max(1.0) as u32))
}

fn opaque_bilinear(src: &[u8], sw: u32, sh: u32, dw: u32, dh: u32) -> Vec<u8> {
    let mut out = vec![0u8; dw as usize * dh as usize * 4];
    if sw == 0 || sh == 0 {
        return out;
    }
    for y in 0..dh {
        let fy = ((y as f32 + 0.5) * sh as f32 / dh as f32 - 0.5).clamp(0.0, (sh - 1) as f32);
        let y0 = fy.floor() as u32;
        let y1 = (y0 + 1).min(sh - 1);
        let ty = fy - y0 as f32;
        for x in 0..dw {
            let fx = ((x as f32 + 0.5) * sw as f32 / dw as f32 - 0.5).clamp(0.0, (sw - 1) as f32);
            let x0 = fx.floor() as u32;
            let x1 = (x0 + 1).min(sw - 1);
            let tx = fx - x0 as f32;
            let i00 = ((y0 * sw + x0) * 4) as usize;
            let i10 = ((y0 * sw + x1) * 4) as usize;
            let i01 = ((y1 * sw + x0) * 4) as usize;
            let i11 = ((y1 * sw + x1) * 4) as usize;
            let di = ((y * dw + x) * 4) as usize;
            for c in 0..3 {
                let top = src[i00 + c] as f32 * (1.0 - tx) + src[i10 + c] as f32 * tx;
                let bot = src[i01 + c] as f32 * (1.0 - tx) + src[i11 + c] as f32 * tx;
                out[di + c] = (top * (1.0 - ty) + bot * ty).round().clamp(0.0, 255.0) as u8;
            }
            out[di + 3] = 255;
        }
    }
    out
}

fn crop_opaque(src: &[u8], sw: i32, sh: i32, x: i32, y: i32, w: i32, h: i32) -> Option<(Vec<u8>, i32, i32)> {
    if x < 0 || y < 0 || w <= 0 || h <= 0 || x + w > sw || y + h > sh {
        return None;
    }
    let mut out = vec![0u8; w as usize * h as usize * 4];
    for row in 0..h {
        let start = (((y + row) * sw + x) * 4) as usize;
        let dst = (row * w * 4) as usize;
        let bytes = w as usize * 4;
        out[dst..dst + bytes].copy_from_slice(&src[start..start + bytes]);
    }
    Some((out, w, h))
}

fn make_bitmap(pixels: Vec<u8>, width: u32, height: u32) -> Option<IconBitmap> {
    let (dw, dh) = scaled_size(width, height)?;
    let out = if dw != width || dh != height {
        opaque_bilinear(&pixels, width, height, dw, dh)
    } else {
        let mut pixels = pixels;
        for p in pixels.chunks_exact_mut(4) {
            p[3] = 255;
        }
        pixels
    };
    if out.chunks_exact(4).all(|p| p[0] == 0 && p[1] == 0 && p[2] == 0) {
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

/// Captures what is currently visible on the desktop for `hwnd` (ignored while minimized).
pub fn capture_window_snapshot(hwnd_id: isize) -> Option<IconBitmap> {
    if hwnd_id == 0 {
        return None;
    }
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if hwnd.0.is_null() || !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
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
        let pixels = if copied { Some(dib.pixels()) } else { None };
        drop(dib);
        let _ = DeleteDC(mem);
        ReleaseDC(None, screen);
        let pixels = pixels?;
        make_bitmap(pixels, width as u32, height as u32)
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
        let raw = if ok { Some(dib.pixels()) } else { None };

        // Trim the invisible DWM resize borders when their geometry is sane.
        let raw = raw?;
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
        let (pixels, pw, ph) = crop_opaque(&raw, width, height, crop_x, crop_y, crop_w, crop_h)?;
        // Minimized Qt/Electron windows often paint only the title strip (≈98% black body).
        // Do not hand that back as a preview; the worker keeps the last visible frame instead.
        if near_black_ratio(&pixels) > 0.95
            || (IsIconic(hwnd).as_bool()
                && looks_like_unpainted_body(&pixels, pw as u32, ph as u32))
        {
            return None;
        }
        let bmp = make_bitmap(pixels, pw as u32, ph as u32);
        drop(dib);
        let _ = DeleteDC(mem);
        bmp
    }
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
                let _ = SetWindowPlacement(self.hwnd, &self.placement);
            }
        }
    }
}

/// Last-resort capture for an already-minimized GPU window whose cached frame was never
/// collected (e.g. the app was minimized before MacDesk started). Briefly restores the window
/// without activation while the topmost Stage Wall still covers it, lets it lay out at the
/// target card aspect so the preview fills the card rather than arriving as a narrow portrait,
/// asks it to paint through PrintWindow, then restores its exact minimized placement. Ordinary
/// Dock previews never call this; only an explicit Stage Wall request does. Returns `None` for
/// topmost/hung windows and backs off if the user activates the window during the capture.
pub fn capture_minimized_window_preview(hwnd_id: isize, target_aspect: f32) -> Option<IconBitmap> {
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
        // A topmost target could rise above the Stage Wall during its brief restore; skip it
        // and let the caller keep the legible placeholder instead.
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
            // Use a roomy desktop-width layout (about 1200 logical px, matching a real Stage
            // Wall hero) instead of the portrait window's narrow minimum width. Otherwise
            // Electron reflows into a squeezed column and the preview still looks cut off.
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
            // Let Electron/Chromium reflow to the temporary card-like size before the first paint.
            std::thread::sleep(Duration::from_millis(240));
        }
        // The restored window stays beneath the full-screen topmost Stage Wall; never activate
        // it or bring it above the cockpit while waiting for a fresh GPU frame.
        for _ in 0..3 {
            std::thread::sleep(Duration::from_millis(100));
            if GetForegroundWindow() == hwnd {
                // The user took over while it was briefly visible; never yank it back.
                guard.restore = false;
                return None;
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

/// Returns the raw window rect; kept private helper for callers that need it.
#[allow(dead_code)]
pub fn window_hwnd(hwnd_id: isize) -> HWND {
    hwnd_from_isize(hwnd_id)
}

#[cfg(test)]
mod tests {
    use super::*;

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
    fn preview_scales_to_fit_limit_without_upscaling() {
        assert_eq!(scaled_size(1920, 1080), Some((480, 270)));
        assert_eq!(scaled_size(300, 200), Some((300, 200)));
        assert_eq!(scaled_size(0, 200), None);
    }
}
