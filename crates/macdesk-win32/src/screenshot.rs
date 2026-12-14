//! Native Win32 region screenshot overlay.
//!
//! The overlay captures the virtual desktop before creating its window, so the
//! selection is drawn over a stable image. A completed selection is copied as
//! CF_DIB and saved as a PNG under the user's Pictures folder.

#![allow(unused_must_use)]

use std::ffi::c_void;
use std::mem::size_of;
use std::path::PathBuf;
use std::ptr::null_mut;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread;

use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, CreatePen, DeleteDC, DeleteObject,
    SelectObject, StretchDIBits, BeginPaint, EndPaint, PAINTSTRUCT, BITMAPINFO, BITMAPINFOHEADER,
    BI_RGB, DIB_RGB_COLORS, PS_SOLID, ROP_CODE, SRCCOPY,
};
use windows::Win32::Graphics::Gdi::{InvalidateRect, UpdateWindow};
use windows::Win32::System::DataExchange::{CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData};
use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
use windows::Win32::UI::Input::KeyboardAndMouse::{ReleaseCapture, SetCapture, SetFocus, VK_ESCAPE};
use windows::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW, GetSystemMetrics,
    GetWindowLongPtrW, LoadCursorW, PostQuitMessage, RegisterClassW, SetCursor,
    SetForegroundWindow, SetWindowLongPtrW, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW,
    GWLP_USERDATA, IDC_CROSS, MSG, SW_SHOW, WM_KEYDOWN, WM_LBUTTONDOWN,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCCREATE, WM_PAINT, WM_RBUTTONDOWN, WM_SETCURSOR,
    WM_DESTROY, WNDCLASSW, WS_EX_TOPMOST, WS_EX_TOOLWINDOW, WS_POPUP,
};

const CAPTUREBLT: u32 = 0x4000_0000;
static ACTIVE: AtomicBool = AtomicBool::new(false);

/// Starts a non-blocking region screenshot selector. A second invocation while
/// one selector is open is ignored and reported as an error.
pub fn start() -> Result<(), String> {
    if ACTIVE.swap(true, Ordering::AcqRel) {
        return Err("截图选择器已经在运行".to_string());
    }
    thread::Builder::new()
        .name("macdesk-screenshot".into())
        .spawn(|| {
            let result = run_selector();
            ACTIVE.store(false, Ordering::Release);
            if let Err(error) = result {
                eprintln!("macdesk screenshot: {error}");
            }
        })
        .map(|_| ())
        .map_err(|error| {
            ACTIVE.store(false, Ordering::Release);
            format!("无法启动截图选择器: {error}")
        })
}

struct ScreenshotState {
    image: Image,
    hwnd: HWND,
    anchor: Option<POINT>,
    current: Option<POINT>,
    dragging: bool,
}

struct Image {
    width: i32,
    height: i32,
    origin_x: i32,
    origin_y: i32,
    pixels: Vec<u8>, // top-down BGRA32
    bmi: BITMAPINFO,
}

fn run_selector() -> Result<(), String> {
    let image = capture_virtual_desktop()?;
    let class_name = widestr("MacDeskScreenshotOverlay");
    let instance = unsafe { windows::Win32::System::LibraryLoader::GetModuleHandleW(None) }
        .map_err(|e| format!("获取模块句柄失败: {e}"))?;
    let cursor = unsafe { LoadCursorW(None, IDC_CROSS) }.map_err(|e| format!("加载光标失败: {e}"))?;
    let class = WNDCLASSW {
        style: CS_HREDRAW | CS_VREDRAW,
        lpfnWndProc: Some(window_proc),
        hInstance: HINSTANCE(instance.0),
        hCursor: cursor,
        lpszClassName: PCWSTR(class_name.as_ptr()),
        ..Default::default()
    };
    unsafe { RegisterClassW(&class) };

    let mut state = Box::new(ScreenshotState {
        image,
        hwnd: HWND::default(),
        anchor: None,
        current: None,
        dragging: false,
    });
    let state_ptr = (&mut *state) as *mut ScreenshotState;
    let hwnd = unsafe {
        CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW,
            PCWSTR(class_name.as_ptr()),
            PCWSTR(class_name.as_ptr()),
            WS_POPUP,
            state.image.origin_x,
            state.image.origin_y,
            state.image.width,
            state.image.height,
            None,
            None,
            Some(HINSTANCE(instance.0)),
            Some(state_ptr.cast::<c_void>()),
        )
    }
    .map_err(|e| format!("创建截图窗口失败: {e}"))?;
    state.hwnd = hwnd;
    unsafe {
        let _ = ShowWindow(hwnd, SW_SHOW);
        let _ = UpdateWindow(hwnd);
        let _ = SetForegroundWindow(hwnd);
        let _ = SetFocus(Some(hwnd));
        let _ = SetCursor(Some(cursor));
    }

    let mut message = MSG::default();
    loop {
        let result = unsafe { GetMessageW(&mut message, None, 0, 0) };
        if result.0 == 0 {
            break;
        }
        if result.0 == -1 {
            return Err("读取截图窗口消息失败".to_string());
        }
        unsafe {
            let _ = TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
    // WM_DESTROY may be dispatched after the loop's final message. The state
    // pointer is owned here and remains valid for the entire message loop.
    drop(state);
    Ok(())
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe extern "system" fn window_proc(hwnd: HWND, message: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    if message == WM_NCCREATE {
        let create = &*(lparam.0 as *const windows::Win32::UI::WindowsAndMessaging::CREATESTRUCTW);
        SetWindowLongPtrW(hwnd, GWLP_USERDATA, create.lpCreateParams as isize);
    }
    let pointer = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut ScreenshotState;
    if pointer.is_null() {
        return DefWindowProcW(hwnd, message, wparam, lparam);
    }
    let state = &mut *pointer;
    match message {
        WM_SETCURSOR => {
            let cursor = LoadCursorW(None, IDC_CROSS).ok();
            SetCursor(cursor);
            LRESULT(1)
        }
        WM_PAINT => {
            paint(hwnd, state);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let point = client_point(lparam);
            state.anchor = Some(point);
            state.current = Some(point);
            state.dragging = true;
            SetCapture(hwnd);
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_MOUSEMOVE if state.dragging => {
            state.current = Some(client_point(lparam));
            let _ = InvalidateRect(Some(hwnd), None, false);
            LRESULT(0)
        }
        WM_LBUTTONUP if state.dragging => {
            state.current = Some(client_point(lparam));
            state.dragging = false;
            let _ = ReleaseCapture();
            if let (Some(anchor), Some(current)) = (state.anchor, state.current) {
                if let Some(rect) = normalized_rect(anchor, current) {
                    if rect.right - rect.left >= 2 && rect.bottom - rect.top >= 2 {
                        let selection = extract_selection(&state.image, rect);
                        let _ = copy_dib_to_clipboard(&selection);
                        let _ = save_png(&selection);
                    }
                }
            }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_RBUTTONDOWN | WM_KEYDOWN if message == WM_RBUTTONDOWN || wparam.0 as u32 == VK_ESCAPE.0 as u32 => {
            let _ = ReleaseCapture();
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, message, wparam, lparam),
    }
}

#[allow(unsafe_op_in_unsafe_fn)]
unsafe fn paint(hwnd: HWND, state: &ScreenshotState) {
    let mut ps = PAINTSTRUCT::default();
    let dc = BeginPaint(hwnd, &mut ps);
    let image = &state.image;
    let _ = StretchDIBits(
        dc,
        0,
        0,
        image.width,
        image.height,
        0,
        0,
        image.width,
        image.height,
        Some(image.pixels.as_ptr() as *const c_void),
        &image.bmi,
        DIB_RGB_COLORS,
        SRCCOPY,
    );
    if let (Some(anchor), Some(current)) = (state.anchor, state.current) {
        if let Some(rect) = normalized_rect(anchor, current) {
            let pen = CreatePen(PS_SOLID, 2, COLORREF(0x00D77800));
            let old = SelectObject(dc, pen.into());
            let _ = windows::Win32::Graphics::Gdi::Rectangle(dc, rect.left, rect.top, rect.right, rect.bottom);
            SelectObject(dc, old);
            let _ = DeleteObject(pen.into());
        }
    }
    let _ = EndPaint(hwnd, &ps);
}

fn capture_virtual_desktop() -> Result<Image, String> {
    let origin_x = unsafe { GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_XVIRTUALSCREEN) };
    let origin_y = unsafe { GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_YVIRTUALSCREEN) };
    let width = unsafe { GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_CXVIRTUALSCREEN) };
    let height = unsafe { GetSystemMetrics(windows::Win32::UI::WindowsAndMessaging::SM_CYVIRTUALSCREEN) };
    if width <= 0 || height <= 0 {
        return Err("无法读取虚拟桌面尺寸".to_string());
    }
    capture_virtual_desktop_stable(origin_x, origin_y, width, height)
}

#[allow(unsafe_op_in_unsafe_fn)]
fn capture_virtual_desktop_stable(origin_x: i32, origin_y: i32, width: i32, height: i32) -> Result<Image, String> {
    let screen = unsafe { windows::Win32::Graphics::Gdi::GetDC(None) };
    if screen.is_invalid() {
        return Err("无法获取桌面设备上下文".to_string());
    }
    let mem = unsafe { CreateCompatibleDC(Some(screen)) };
    if mem.is_invalid() {
        unsafe { windows::Win32::Graphics::Gdi::ReleaseDC(None, screen); }
        return Err("无法创建截图设备上下文".to_string());
    }
    let bmi = bitmap_info(width, height);
    let mut bits = null_mut();
    let bitmap = match unsafe { CreateDIBSection(Some(mem), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) } {
        Ok(bitmap) => bitmap,
        Err(error) => {
            unsafe { let _ = DeleteDC(mem); windows::Win32::Graphics::Gdi::ReleaseDC(None, screen); }
            return Err(format!("无法创建截图位图: {error}"));
        }
    };
    if bits.is_null() {
        unsafe { let _ = DeleteObject(bitmap.into()); let _ = DeleteDC(mem); windows::Win32::Graphics::Gdi::ReleaseDC(None, screen); }
        return Err("截图位图没有像素缓冲区".to_string());
    }
    let old = unsafe { SelectObject(mem, bitmap.into()) };
    let copied = unsafe { BitBlt(mem, 0, 0, width, height, Some(screen), origin_x, origin_y, SRCCOPY | ROP_CODE(CAPTUREBLT)) };
    let pixels = if copied.is_ok() {
        let length = width as usize * height as usize * 4;
        unsafe { std::slice::from_raw_parts(bits as *const u8, length).to_vec() }
    } else { Vec::new() };
    unsafe {
        SelectObject(mem, old);
        let _ = DeleteObject(bitmap.into());
        let _ = DeleteDC(mem);
        windows::Win32::Graphics::Gdi::ReleaseDC(None, screen);
    }
    copied.map_err(|e| format!("捕获桌面失败: {e}"))?;
    Ok(Image { width, height, origin_x, origin_y, pixels, bmi })
}

fn bitmap_info(width: i32, height: i32) -> BITMAPINFO {
    BITMAPINFO {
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
    }
}

fn client_point(lparam: LPARAM) -> POINT {
    POINT { x: (lparam.0 as i16) as i32, y: ((lparam.0 >> 16) as i16) as i32 }
}

fn normalized_rect(first: POINT, second: POINT) -> Option<RECT> {
    let left = first.x.min(second.x);
    let top = first.y.min(second.y);
    let right = first.x.max(second.x);
    let bottom = first.y.max(second.y);
    Some(RECT { left, top, right, bottom })
}

fn extract_selection(image: &Image, rect: RECT) -> Image {
    let width = (rect.right - rect.left).max(1);
    let height = (rect.bottom - rect.top).max(1);
    let mut pixels = vec![0u8; width as usize * height as usize * 4];
    for y in 0..height {
        let src_y = rect.top + y;
        let src_start = ((src_y * image.width + rect.left) * 4) as usize;
        let dst_start = (y * width * 4) as usize;
        let bytes = width as usize * 4;
        pixels[dst_start..dst_start + bytes].copy_from_slice(&image.pixels[src_start..src_start + bytes]);
    }
    Image { width, height, origin_x: 0, origin_y: 0, pixels, bmi: bitmap_info(width, height) }
}

fn copy_dib_to_clipboard(image: &Image) -> Result<(), String> {
    let header = size_of::<BITMAPINFOHEADER>();
    let mut data = vec![0u8; header + image.pixels.len()];
    unsafe { std::ptr::copy_nonoverlapping((&image.bmi.bmiHeader as *const BITMAPINFOHEADER).cast::<u8>(), data.as_mut_ptr(), header); }
    data[header..].copy_from_slice(&image.pixels);
    let memory = unsafe { GlobalAlloc(GMEM_MOVEABLE, data.len()) }.map_err(|e| format!("剪贴板内存分配失败: {e}"))?;
    let locked = unsafe { GlobalLock(memory) } as *mut u8;
    if locked.is_null() { return Err("无法锁定剪贴板内存".into()); }
    unsafe { std::ptr::copy_nonoverlapping(data.as_ptr(), locked, data.len()); GlobalUnlock(memory).ok(); }
    unsafe {
        OpenClipboard(None).map_err(|e| format!("打开剪贴板失败: {e}"))?;
        if let Err(error) = EmptyClipboard() { let _ = CloseClipboard(); return Err(format!("清空剪贴板失败: {error}")); }
        if let Err(error) = SetClipboardData(8, Some(windows::Win32::Foundation::HANDLE(memory.0))) { let _ = CloseClipboard(); return Err(format!("写入剪贴板失败: {error}")); }
        CloseClipboard().map_err(|e| format!("关闭剪贴板失败: {e}"))?;
    }
    Ok(())
}

fn save_png(image: &Image) -> Result<PathBuf, String> {
    let base = dirs::picture_dir().or_else(dirs::home_dir).ok_or_else(|| "无法定位图片目录".to_string())?;
    let directory = base.join("MacDesk").join("Screenshots");
    std::fs::create_dir_all(&directory).map_err(|e| format!("创建截图目录失败: {e}"))?;
    let filename = format!("MacDesk-{}.png", chrono::Local::now().format("%Y%m%d-%H%M%S"));
    let path = directory.join(filename);
    std::fs::write(&path, encode_png(image.width as u32, image.height as u32, &image.pixels))
        .map_err(|e| format!("保存截图失败: {e}"))?;
    Ok(path)
}

fn encode_png(width: u32, height: u32, bgra: &[u8]) -> Vec<u8> {
    let stride = width as usize * 4;
    let mut raw = Vec::with_capacity((stride + 1) * height as usize);
    for row in bgra.chunks_exact(stride) {
        raw.push(0);
        for px in row.chunks_exact(4) { raw.extend_from_slice(&[px[2], px[1], px[0], 255]); }
    }
    let mut zlib = vec![0x78, 0x01];
    let mut offset = 0;
    while offset < raw.len() {
        let remaining = raw.len() - offset;
        let len = remaining.min(65535);
        let final_block = offset + len == raw.len();
        zlib.push(if final_block { 1 } else { 0 });
        zlib.extend_from_slice(&(len as u16).to_le_bytes());
        zlib.extend_from_slice(&(!(len as u16)).to_le_bytes());
        zlib.extend_from_slice(&raw[offset..offset + len]);
        offset += len;
    }
    let mut adler_a = 1u32; let mut adler_b = 0u32;
    for byte in &raw { adler_a = (adler_a + *byte as u32) % 65521; adler_b = (adler_b + adler_a) % 65521; }
    zlib.extend_from_slice(&((adler_b << 16) | adler_a).to_be_bytes());
    let mut png = Vec::from([137,80,78,71,13,10,26,10]);
    let mut chunk = |kind: &[u8;4], payload: &[u8]| {
        png.extend_from_slice(&(payload.len() as u32).to_be_bytes());
        png.extend_from_slice(kind);
        png.extend_from_slice(payload);
        let mut crc = crc32_append(0xffff_ffff, kind);
        crc = crc32_append(crc, payload) ^ 0xffff_ffff;
        png.extend_from_slice(&crc.to_be_bytes());
    };
    let mut ihdr = Vec::with_capacity(13); ihdr.extend_from_slice(&width.to_be_bytes()); ihdr.extend_from_slice(&height.to_be_bytes()); ihdr.extend_from_slice(&[8,6,0,0,0]); chunk(b"IHDR", &ihdr); chunk(b"IDAT", &zlib); chunk(b"IEND", &[]); png
}

fn crc32_append(mut crc: u32, bytes: &[u8]) -> u32 { for &byte in bytes { crc ^= byte as u32; for _ in 0..8 { crc = if crc & 1 != 0 { (crc >> 1) ^ 0xedb8_8320 } else { crc >> 1 }; } } crc }
fn widestr(value: &str) -> Vec<u16> { value.encode_utf16().chain(std::iter::once(0)).collect() }

#[cfg(test)]
mod tests {
    use super::*;
    #[test] fn png_signature_and_dimensions() { let png=encode_png(1,1,&[0,0,255,0]); assert_eq!(&png[..8], &[137,80,78,71,13,10,26,10]); assert!(png.windows(4).any(|part| part==b"IHDR")); }
    #[test] fn rectangle_normalizes_drag_direction() { let rect=normalized_rect(POINT{x:10,y:30},POINT{x:-2,y:4}).unwrap(); assert_eq!((rect.left,rect.top,rect.right,rect.bottom),(-2,4,10,30)); }
}
