use crate::canvas::{GlassCanvas, GlassPanelCache};
use crate::device::GpuDevice;
use anyhow::{anyhow, Context, Result};
use parking_lot::Mutex;
use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Once, OnceLock};
use windows::core::{PCSTR, PCWSTR};
use windows::Win32::Foundation::{COLORREF, HINSTANCE, HWND, LPARAM, LRESULT, POINT, RECT, WPARAM};
use windows::Win32::Graphics::Direct2D::Common::{
    D2D1_ALPHA_MODE_PREMULTIPLIED, D2D1_PIXEL_FORMAT, D2D_RECT_F,
};
use windows::Win32::Graphics::Direct2D::{
    ID2D1Bitmap1, D2D1_ANTIALIAS_MODE_ALIASED, D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
    D2D1_BITMAP_OPTIONS_TARGET, D2D1_BITMAP_PROPERTIES1,
};
use windows::Win32::Graphics::DirectComposition::{
    IDCompositionSurface, IDCompositionTarget, IDCompositionVisual,
};
use windows_numerics::Matrix3x2;
use windows::Win32::Graphics::Dxgi::Common::{
    DXGI_ALPHA_MODE_PREMULTIPLIED, DXGI_FORMAT_B8G8R8A8_UNORM, DXGI_SAMPLE_DESC,
};
use windows::Win32::Graphics::Dxgi::{
    IDXGISurface, IDXGISwapChain1, DXGI_PRESENT, DXGI_SCALING_STRETCH,
    DXGI_SWAP_CHAIN_DESC1, DXGI_SWAP_EFFECT_FLIP_DISCARD, DXGI_USAGE_RENDER_TARGET_OUTPUT,
};
use windows::Win32::Graphics::Gdi::{ClientToScreen, ScreenToClient};
use windows::Win32::System::LibraryLoader::{GetModuleHandleW, GetProcAddress, LoadLibraryW};
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::{
    GetRawInputData, RegisterRawInputDevices, HRAWINPUT, RAWINPUT, RAWINPUTDEVICE, RAWINPUTHEADER,
    RIDEV_INPUTSINK, RIDEV_REMOVE, RID_INPUT,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetFocus, ReleaseCapture, SetCapture, SetFocus, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT,
};
const WM_SETFOCUS: u32 = 0x0007;
const WM_KILLFOCUS: u32 = 0x0008;
const WM_ENDSESSION: u32 = 0x0016;
const WM_MOUSEACTIVATE: u32 = 0x0021;
const MA_NOACTIVATE: isize = 3;
const WM_INPUTLANGCHANGE: u32 = 0x0051;
const WM_IME_STARTCOMPOSITION: u32 = 0x010D;
const WM_IME_ENDCOMPOSITION: u32 = 0x010E;
const WM_IME_COMPOSITION: u32 = 0x010F;
const WM_POWERBROADCAST: u32 = 0x0218;
const WM_DEVICECHANGE: u32 = 0x0219;
const DBT_DEVNODES_CHANGED: usize = 0x0007;
const DBT_DEVICEARRIVAL: usize = 0x8000;
const DBT_DEVICEREMOVECOMPLETE: usize = 0x8004;
const WM_IME_SETCONTEXT: u32 = 0x0281;
const WM_IME_NOTIFY: u32 = 0x0282;
const WM_IME_CHAR: u32 = 0x0286;
const WM_IME_REQUEST: u32 = 0x0288;
const WM_MOUSELEAVE: u32 = 0x02A3;
const WM_WTSSESSION_CHANGE: u32 = 0x02B1;
const WM_CAPTURECHANGED: u32 = 0x0215;
const WM_INPUT: u32 = 0x00FF;
const WM_SETTINGCHANGE: u32 = 0x001A;
const WM_DISPLAYCHANGE: u32 = 0x007E;
const WM_DPICHANGED: u32 = 0x02E0;
const PBT_APMRESUMESUSPEND: usize = 0x0007;
const PBT_APMPOWERSTATUSCHANGE: usize = 0x000A;
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
const WTS_SESSION_LOCK: usize = 0x7;
const WTS_SESSION_UNLOCK: usize = 0x8;
const RI_MOUSE_ANY_DOWN: u16 = 0x0001 | 0x0004 | 0x0010; // LBUTTON | RBUTTON | MBUTTON down
const VK_PROCESSKEY: u16 = 0x00E5;

const DXGI_ERROR_DEVICE_REMOVED_HR: i32 = 0x887A_0005u32 as i32;
const DXGI_ERROR_DEVICE_RESET_HR: i32 = 0x887A_0007u32 as i32;
const D2DERR_RECREATE_TARGET_HR: i32 = 0x8899_000Cu32 as i32;

const ISC_SHOWUICOMPOSITIONWINDOW: isize = 0x8000_0000u32 as isize;
const CFS_FORCE_POSITION: u32 = 0x0020;
const CFS_EXCLUDE: u32 = 0x0080;
const GCS_COMPSTR: u32 = 0x0008;
const GCS_RESULTSTR: u32 = 0x0800;
const IMR_QUERYCHARPOSITION: usize = 0x0006;
const IMN_CHANGECANDIDATE: usize = 0x0003;
const IMN_OPENCANDIDATE: usize = 0x0005;
const IMN_SETOPENSTATUS: usize = 0x0008;
const NI_COMPOSITIONSTR: u32 = 0x0015;
const CPS_COMPLETE: u32 = 0x0001;

static RAW_MOUSE_MOVED: AtomicBool = AtomicBool::new(false);
static RAW_MOUSE_CLICKED: AtomicBool = AtomicBool::new(false);
static RAW_SINK_ACTIVE: AtomicBool = AtomicBool::new(false);
static WM_TASKBAR_CREATED: AtomicU32 = AtomicU32::new(0);
static DCOMP_NEEDS_COMMIT: AtomicBool = AtomicBool::new(false);
mod file_drop;
static ANY_WIN_EVENT: AtomicBool = AtomicBool::new(false);

/// Returns true if any window hid/released or shifted its DirectComposition visual since last check.
pub fn take_dcomp_needs_commit() -> bool {
    DCOMP_NEEDS_COMMIT.swap(false, Ordering::AcqRel)
}

/// Fast-path check: returns true if ANY window has pushed a Win32 event since last drain.
#[inline]
pub fn has_any_window_event() -> bool {
    ANY_WIN_EVENT.load(Ordering::Acquire)
}

/// Clears the global window-event flag right BEFORE draining all view event queues.
#[inline]
pub fn clear_any_window_event() {
    ANY_WIN_EVENT.store(false, Ordering::Release);
}

/// Registers a zero-polling Win32 Raw Input mouse sink (`RIDEV_INPUTSINK`) on `hwnd`.
/// When the mouse is stationary, Windows delivers ZERO messages so the main loop sleeps at 0 Hz;
/// the instant the user moves or clicks anywhere on screen, `WM_INPUT` wakes the loop in `<50us`!
pub fn register_raw_mouse_sink(hwnd: HWND) -> bool {
    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01, // HID_USAGE_PAGE_GENERIC
        usUsage: 0x02,     // HID_USAGE_GENERIC_MOUSE
        dwFlags: RIDEV_INPUTSINK,
        hwndTarget: hwnd,
    };
    let ok = unsafe {
        RegisterRawInputDevices(&[rid], std::mem::size_of::<RAWINPUTDEVICE>() as u32).is_ok()
    };
    if ok {
        RAW_SINK_ACTIVE.store(true, Ordering::Release);
    }
    ok
}

/// Temporarily unregisters `RIDEV_INPUTSINK` (`RIDEV_REMOVE`) during fullscreen games, lock screen,
/// or all-pinned idle mode so 1000-8000Hz gaming mice generate ZERO wakeups on MacDesk!
pub fn unregister_raw_mouse_sink() -> bool {
    if !RAW_SINK_ACTIVE.load(Ordering::Acquire) {
        return true;
    }
    let rid = RAWINPUTDEVICE {
        usUsagePage: 0x01,
        usUsage: 0x02,
        dwFlags: RIDEV_REMOVE,
        hwndTarget: HWND::default(),
    };
    let ok = unsafe {
        RegisterRawInputDevices(&[rid], std::mem::size_of::<RAWINPUTDEVICE>() as u32).is_ok()
    };
    if ok {
        RAW_SINK_ACTIVE.store(false, Ordering::Release);
        RAW_MOUSE_MOVED.store(false, Ordering::Release);
        RAW_MOUSE_CLICKED.store(false, Ordering::Release);
    }
    ok
}

pub fn is_raw_mouse_sink_active() -> bool {
    RAW_SINK_ACTIVE.load(Ordering::Acquire)
}

/// Registers `WM_WTSSESSION_CHANGE` (`WTS_SESSION_LOCK` / `WTS_SESSION_UNLOCK`) on `hwnd` via `wtsapi32.dll`.
pub fn register_wts_session_notifications(hwnd: HWND) -> bool {
    type FnWtsRegister = unsafe extern "system" fn(HWND, u32) -> i32;
    unsafe {
        let dll: Vec<u16> = "wtsapi32.dll\0".encode_utf16().collect();
        let Ok(hmod) = LoadLibraryW(PCWSTR(dll.as_ptr())) else {
            return false;
        };
        let Some(p) = GetProcAddress(hmod, PCSTR(b"WTSRegisterSessionNotification\0".as_ptr())) else {
            return false;
        };
        let func: FnWtsRegister = std::mem::transmute(p);
        func(hwnd, 0 /* NOTIFY_FOR_THIS_SESSION */) != 0
    }
}

pub fn unregister_wts_session_notifications(hwnd: HWND) {
    type FnWtsUnregister = unsafe extern "system" fn(HWND) -> i32;
    unsafe {
        let dll: Vec<u16> = "wtsapi32.dll\0".encode_utf16().collect();
        if let Ok(hmod) = GetModuleHandleW(PCWSTR(dll.as_ptr())) {
            if let Some(p) =
                GetProcAddress(hmod, PCSTR(b"WTSUnRegisterSessionNotification\0".as_ptr()))
            {
                let func: FnWtsUnregister = std::mem::transmute(p);
                let _ = func(hwnd);
            }
        }
    }
}

/// Atomically drains raw-mouse activity flags set by `WM_INPUT`.
/// Returns `(had_mouse_event, had_button_down)`.
pub fn take_raw_mouse_flags() -> (bool, bool) {
    let moved = RAW_MOUSE_MOVED.swap(false, Ordering::AcqRel);
    let clicked = RAW_MOUSE_CLICKED.swap(false, Ordering::AcqRel);
    (moved, clicked)
}

#[repr(C)]
struct CompositionForm {
    dw_style: u32,
    pt_current_pos: POINT,
    rc_area: RECT,
}

#[repr(C)]
struct CandidateForm {
    dw_index: u32,
    dw_style: u32,
    pt_current_pos: POINT,
    rc_area: RECT,
}

#[repr(C)]
struct ImeCharPosition {
    dw_size: u32,
    dw_char_pos: u32,
    pt: POINT,
    c_line_height: u32,
    rc_document: RECT,
}

type FnImmAssociateContext = unsafe extern "system" fn(HWND, isize) -> isize;
type FnImmGetContext = unsafe extern "system" fn(HWND) -> isize;
type FnImmReleaseContext = unsafe extern "system" fn(HWND, isize) -> i32;
type FnImmSetCompositionWindow = unsafe extern "system" fn(isize, *const CompositionForm) -> i32;
type FnImmSetCandidateWindow = unsafe extern "system" fn(isize, *const CandidateForm) -> i32;
type FnImmGetCompositionStringW =
    unsafe extern "system" fn(isize, u32, *mut c_void, u32) -> i32;
type FnImmNotifyIme = unsafe extern "system" fn(isize, u32, u32, u32) -> i32;

struct Imm32Api {
    associate_context: FnImmAssociateContext,
    get_context: FnImmGetContext,
    release_context: FnImmReleaseContext,
    set_composition_window: FnImmSetCompositionWindow,
    set_candidate_window: FnImmSetCandidateWindow,
    get_composition_string_w: FnImmGetCompositionStringW,
    notify_ime: FnImmNotifyIme,
}

fn imm32() -> Option<&'static Imm32Api> {
    static API: OnceLock<Option<Imm32Api>> = OnceLock::new();
    API.get_or_init(|| unsafe {
        let dll: Vec<u16> = "imm32.dll\0".encode_utf16().collect();
        let hmod = LoadLibraryW(PCWSTR(dll.as_ptr())).ok()?;
        let p_assoc = GetProcAddress(hmod, PCSTR(b"ImmAssociateContext\0".as_ptr()))?;
        let p_get = GetProcAddress(hmod, PCSTR(b"ImmGetContext\0".as_ptr()))?;
        let p_rel = GetProcAddress(hmod, PCSTR(b"ImmReleaseContext\0".as_ptr()))?;
        let p_comp = GetProcAddress(hmod, PCSTR(b"ImmSetCompositionWindow\0".as_ptr()))?;
        let p_cand = GetProcAddress(hmod, PCSTR(b"ImmSetCandidateWindow\0".as_ptr()))?;
        let p_str = GetProcAddress(hmod, PCSTR(b"ImmGetCompositionStringW\0".as_ptr()))?;
        let p_notify = GetProcAddress(hmod, PCSTR(b"ImmNotifyIME\0".as_ptr()))?;
        Some(Imm32Api {
            associate_context: std::mem::transmute(p_assoc),
            get_context: std::mem::transmute(p_get),
            release_context: std::mem::transmute(p_rel),
            set_composition_window: std::mem::transmute(p_comp),
            set_candidate_window: std::mem::transmute(p_cand),
            get_composition_string_w: std::mem::transmute(p_str),
            notify_ime: std::mem::transmute(p_notify),
        })
    })
    .as_ref()
}

/// Disables legacy/TSF IME attachment on a non-text shell window (`ImmAssociateContext(hwnd, 0)`).
/// Prevents 3rd-party IMEs from attaching to MenuBar/Dock/Island/Widgets while preserving full
/// Chinese/IME input inside Launchpad, Widget/Relay Editors, and StageWall quick-reply!
fn disable_ime_for_hwnd(hwnd: HWND) {
    if let Some(imm) = imm32() {
        unsafe {
            let _ = (imm.associate_context)(hwnd, 0);
        }
    }
}

/// Reads an IMM32 UTF-16 composition or result string cleanly without double-conversion.
unsafe fn read_imm_string(imm: &Imm32Api, himc: isize, index: u32) -> Option<String> {
    let bytes = unsafe { (imm.get_composition_string_w)(himc, index, std::ptr::null_mut(), 0) };
    if bytes <= 0 {
        return Some(String::new());
    }
    let words = (bytes as usize) / 2;
    let mut buf = vec![0u16; words];
    let got = unsafe {
        (imm.get_composition_string_w)(himc, index, buf.as_mut_ptr() as *mut c_void, bytes as u32)
    };
    if got <= 0 {
        return Some(String::new());
    }
    let actual_words = (got as usize / 2).min(buf.len());
    Some(String::from_utf16_lossy(&buf[..actual_words]))
}

/// Anchors Windows 10/11 TSF Microsoft Pinyin, Sogou, WeType, QQ Pinyin, and Rime composition &
/// candidate windows to the exact client physical caret position `(px, py, ph)` so the IME popup
/// follows the cursor instead of snapping to monitor `(0, 0)`!
unsafe fn apply_ime_position(hwnd: HWND, px: i32, py: i32, ph: i32) {
    let ph = ph.max(14);
    unsafe {
        if GetFocus() == hwnd {
            let _ = CreateCaret(hwnd, None, 1, ph);
            let _ = SetCaretPos(px, py);
        }
        if let Some(imm) = imm32() {
            let himc = (imm.get_context)(hwnd);
            if himc != 0 {
                let comp = CompositionForm {
                    dw_style: CFS_FORCE_POSITION,
                    pt_current_pos: POINT { x: px, y: py },
                    rc_area: RECT {
                        left: px,
                        top: py,
                        right: px + 2,
                        bottom: py + ph,
                    },
                };
                let _ = (imm.set_composition_window)(himc, &comp);

                let cand = CandidateForm {
                    dw_index: 0,
                    dw_style: CFS_EXCLUDE,
                    pt_current_pos: POINT { x: px, y: py },
                    rc_area: RECT {
                        left: px,
                        top: py,
                        right: px + 2,
                        bottom: py + ph + 4,
                    },
                };
                let _ = (imm.set_candidate_window)(himc, &cand);
                let _ = (imm.release_context)(hwnd, himc);
            }
        }
    }
}

use windows::Win32::UI::Shell::{DragAcceptFiles, DragFinish, HDROP};
use windows::Win32::UI::WindowsAndMessaging::{
    BringWindowToTop, CS_DBLCLKS, CreateCaret, CreateWindowExW, DefWindowProcW, DestroyCaret,
    DestroyWindow, GWL_EXSTYLE, GWLP_USERDATA, GetWindowLongPtrW, GetWindowRect, HWND_BOTTOM,
    HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, IDC_ARROW, IsIconic, IsWindowVisible, LWA_ALPHA,
    LoadCursorW, RegisterClassExW, RegisterWindowMessageW, SW_HIDE, SW_RESTORE, SW_SHOW,
    SW_SHOWNOACTIVATE, SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER,
    SWP_SHOWWINDOW, SetCaretPos, SetForegroundWindow, SetLayeredWindowAttributes,
    SetWindowLongPtrW, SetWindowPos, ShowWindow, WINDOW_EX_STYLE, WM_ACTIVATE, WM_CHAR, WM_CLOSE,
    WM_DROPFILES, WM_KEYDOWN, WM_LBUTTONDBLCLK, WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MBUTTONDOWN,
    WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_NCHITTEST, WM_RBUTTONDOWN, WM_RBUTTONUP, WM_SYSKEYDOWN,
    WM_USER, WNDCLASSEXW, WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_NOREDIRECTIONBITMAP,
    WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
};
const HTTRANSPARENT: isize = -1;

pub const WM_APP_TRAY: u32 = WM_USER + 0x42;
pub const WM_APP_WAKE: u32 = WM_USER + 0x43;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MouseButton {
    Left,
    Right,
    Middle,
}

#[derive(Debug, Clone)]
pub enum WindowEvent {
    PointerMove { x: f32, y: f32 },
    PointerLeave,
    PointerDown { x: f32, y: f32, button: MouseButton, shift: bool },
    PointerUp { x: f32, y: f32, button: MouseButton },
    DoubleClick { x: f32, y: f32 },
    Wheel { x: f32, y: f32, delta: i16 },
    KeyDown { vk: u16 },
    Char { ch: char },
    ImePreedit(String),
    ImeCommit(String),
    FileDrag(Option<(f32, f32)>),
    DroppedFiles { paths: Vec<String>, point: Option<(f32, f32)> },
    Deactivated,
    CaptureLost,
    CloseRequested,
    TrayClick { right: bool },
    SettingChanged,
    DisplayChanged,
    TaskbarCreated,
    SessionLocked(bool),
    PowerResume,
    PowerStatusChanged,
    DevicesChanged,
    EndSession,
}

#[derive(Debug, Clone, Copy)]
pub struct WindowSpec {
    pub x: i32,
    pub y: i32,
    pub width: i32,
    pub height: i32,
    pub topmost: bool,
    pub no_activate: bool,
    pub accept_drops: bool,
    pub desktop_layer: bool,
}

/// Interior-mutable Win32 message sink so synchronous Win32 re-entrancy into `wnd_proc`
/// (e.g., `SetFocus` -> `WM_SETFOCUS` or `DefWindowProcW` -> `WM_IME_REQUEST`) NEVER creates
/// aliasing `&mut WindowSink` references!
struct WindowSink {
    queue: Arc<Mutex<VecDeque<WindowEvent>>>,
    dpi_scale: Cell<f32>,
    tracking_leave: Cell<bool>,
    click_through: Cell<bool>,
    no_raise_on_click: Cell<bool>,
    no_activate: bool,
    ime_caret_phys: Cell<Option<(i32, i32, i32)>>,
    ime_composing: Cell<bool>,
    high_surrogate: Cell<u16>,
}

#[repr(C)]
struct AccentPolicy {
    accent_state: i32,
    accent_flags: i32,
    gradient_color: u32,
    animation_id: i32,
}

#[repr(C)]
struct WindowCompositionAttribData {
    attrib: i32,
    pv_data: *mut AccentPolicy,
    cb_data: usize,
}

type FnSetWindowCompositionAttribute =
    unsafe extern "system" fn(HWND, *mut WindowCompositionAttribData) -> i32;

fn register_class() -> Vec<u16> {
    static INIT: Once = Once::new();
    let cls: Vec<u16> = "MacDeskRS_ComposedSurface\0".encode_utf16().collect();
    INIT.call_once(|| unsafe {
        let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
        let wc = WNDCLASSEXW {
            cbSize: std::mem::size_of::<WNDCLASSEXW>() as u32,
            style: CS_DBLCLKS,
            lpfnWndProc: Some(wnd_proc),
            hInstance: hinst,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            lpszClassName: PCWSTR(cls.as_ptr()),
            ..Default::default()
        };
        RegisterClassExW(&wc);
        let tb_msg_w: Vec<u16> = "TaskbarCreated\0".encode_utf16().collect();
        let tb_msg = RegisterWindowMessageW(PCWSTR(tb_msg_w.as_ptr()));
        if tb_msg != 0 {
            WM_TASKBAR_CREATED.store(tb_msg, Ordering::Release);
        }
    });
    cls
}

fn low_word_i16(v: isize) -> i16 {
    (v & 0xFFFF) as u16 as i16
}

fn high_word_i16(v: isize) -> i16 {
    ((v >> 16) & 0xFFFF) as u16 as i16
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    unsafe {
        let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const WindowSink;
        if !ptr.is_null() {
            // Shared immutable reference ONLY — completely sound across synchronous Win32 re-entrancy!
            let sink: &WindowSink = &*ptr;
            let scale = sink.dpi_scale.get().max(0.5);
            let push = |ev: WindowEvent| {
                ANY_WIN_EVENT.store(true, Ordering::Release);
                let mut q = sink.queue.lock();
                if q.len() < 256 {
                    q.push_back(ev);
                }
            };

            let tb_msg = WM_TASKBAR_CREATED.load(Ordering::Acquire);
            if tb_msg != 0 && msg == tb_msg {
                push(WindowEvent::TaskbarCreated);
                return LRESULT(0);
            }

            match msg {
                WM_NCHITTEST => {
                    if sink.click_through.get() {
                        return LRESULT(HTTRANSPARENT);
                    }
                }
                WM_MOUSEACTIVATE => {
                    if sink.no_raise_on_click.get() {
                        return LRESULT(MA_NOACTIVATE);
                    }
                }
                WM_MOUSEMOVE => {
                    if !sink.tracking_leave.get() {
                        let mut tme = TRACKMOUSEEVENT {
                            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                            dwFlags: TME_LEAVE,
                            hwndTrack: hwnd,
                            dwHoverTime: 0,
                        };
                        let _ = TrackMouseEvent(&mut tme);
                        sink.tracking_leave.set(true);
                    }
                    let x = low_word_i16(lparam.0) as f32 / scale;
                    let y = high_word_i16(lparam.0) as f32 / scale;
                    push(WindowEvent::PointerMove { x, y });
                    return LRESULT(0);
                }
                WM_MOUSELEAVE => {
                    sink.tracking_leave.set(false);
                    push(WindowEvent::PointerLeave);
                    return LRESULT(0);
                }
                WM_LBUTTONDOWN => {
                    if !sink.no_activate
                        && !sink.no_raise_on_click.get()
                        && !sink.click_through.get()
                        && GetFocus() != hwnd
                    {
                        let _ = SetFocus(Some(hwnd));
                    }
                    let x = low_word_i16(lparam.0) as f32 / scale;
                    let y = high_word_i16(lparam.0) as f32 / scale;
                    push(WindowEvent::PointerDown {
                        shift: wparam.0 & 0x0004 != 0, // MK_SHIFT at button down
                        x,
                        y,
                        button: MouseButton::Left,
                    });
                    return LRESULT(0);
                }
                WM_LBUTTONUP => {
                    let x = low_word_i16(lparam.0) as f32 / scale;
                    let y = high_word_i16(lparam.0) as f32 / scale;
                    push(WindowEvent::PointerUp {
                        x,
                        y,
                        button: MouseButton::Left,
                    });
                    return LRESULT(0);
                }
                WM_RBUTTONDOWN => {
                    let x = low_word_i16(lparam.0) as f32 / scale;
                    let y = high_word_i16(lparam.0) as f32 / scale;
                    push(WindowEvent::PointerDown {
                        shift: wparam.0 & 0x0004 != 0, // MK_SHIFT at button down
                        x,
                        y,
                        button: MouseButton::Right,
                    });
                    return LRESULT(0);
                }
                WM_RBUTTONUP => {
                    let x = low_word_i16(lparam.0) as f32 / scale;
                    let y = high_word_i16(lparam.0) as f32 / scale;
                    push(WindowEvent::PointerUp {
                        x,
                        y,
                        button: MouseButton::Right,
                    });
                    return LRESULT(0);
                }
                WM_MBUTTONDOWN => {
                    let x = low_word_i16(lparam.0) as f32 / scale;
                    let y = high_word_i16(lparam.0) as f32 / scale;
                    push(WindowEvent::PointerDown {
                        shift: wparam.0 & 0x0004 != 0, // MK_SHIFT at button down
                        x,
                        y,
                        button: MouseButton::Middle,
                    });
                    return LRESULT(0);
                }
                WM_LBUTTONDBLCLK => {
                    let x = low_word_i16(lparam.0) as f32 / scale;
                    let y = high_word_i16(lparam.0) as f32 / scale;
                    push(WindowEvent::DoubleClick { x, y });
                    return LRESULT(0);
                }
                WM_MOUSEWHEEL => {
                    let delta = high_word_i16(wparam.0 as isize);
                    let mut pt = POINT {
                        x: low_word_i16(lparam.0) as i32,
                        y: high_word_i16(lparam.0) as i32,
                    };
                    let _ = ScreenToClient(hwnd, &mut pt);
                    push(WindowEvent::Wheel {
                        x: pt.x as f32 / scale,
                        y: pt.y as f32 / scale,
                        delta,
                    });
                    return LRESULT(0);
                }
                WM_KEYDOWN | WM_SYSKEYDOWN => {
                    let vk = (wparam.0 & 0xFFFF) as u16;
                    // Let Alt+F4 and active IME-intercepted keystrokes (VK_PROCESSKEY) pass natively
                    if (msg == WM_SYSKEYDOWN && vk == 0x73) || vk == VK_PROCESSKEY {
                        return DefWindowProcW(hwnd, msg, wparam, lparam);
                    }
                    push(WindowEvent::KeyDown { vk });
                    return LRESULT(0);
                }
                WM_CHAR => {
                    let code = (wparam.0 & 0xFFFF) as u16;
                    if (0xD800..=0xDBFF).contains(&code) {
                        sink.high_surrogate.set(code);
                    } else if (0xDC00..=0xDFFF).contains(&code) {
                        let hi = sink.high_surrogate.replace(0);
                        if hi != 0 {
                            let cp = 0x10000
                                + (((hi as u32 - 0xD800) << 10) | (code as u32 - 0xDC00));
                            if let Some(ch) = char::from_u32(cp) {
                                push(WindowEvent::Char { ch });
                            }
                        }
                    } else {
                        sink.high_surrogate.set(0);
                        if let Some(ch) = char::from_u32(code as u32) {
                            push(WindowEvent::Char { ch });
                        }
                    }
                    return LRESULT(0);
                }
                WM_SETFOCUS => {
                    if let Some((px, py, ph)) = sink.ime_caret_phys.get() {
                        apply_ime_position(hwnd, px, py, ph);
                    }
                }
                WM_KILLFOCUS => {
                    let _ = DestroyCaret();
                    if sink.ime_composing.replace(false) {
                        push(WindowEvent::ImePreedit(String::new()));
                    }
                    sink.high_surrogate.set(0);
                }
                WM_INPUTLANGCHANGE => {
                    if sink.ime_composing.replace(false) {
                        push(WindowEvent::ImePreedit(String::new()));
                    }
                }
                WM_IME_SETCONTEXT => {
                    if let Some((px, py, ph)) = sink.ime_caret_phys.get() {
                        apply_ime_position(hwnd, px, py, ph);
                    }
                    // Hide the legacy floating Win98 white composition box; MacDesk renders
                    // inline accented preedit right inside the Direct2D input field while keeping
                    // the modern Win11 / Sogou / WeType candidate popup anchored right underneath!
                    let filtered = LPARAM(lparam.0 & !ISC_SHOWUICOMPOSITIONWINDOW);
                    return DefWindowProcW(hwnd, msg, wparam, filtered);
                }
                WM_IME_STARTCOMPOSITION => {
                    sink.ime_composing.set(true);
                    if let Some((px, py, ph)) = sink.ime_caret_phys.get() {
                        apply_ime_position(hwnd, px, py, ph);
                    }
                    push(WindowEvent::ImePreedit(String::new()));
                    return LRESULT(0);
                }
                WM_IME_COMPOSITION => {
                    if let Some((px, py, ph)) = sink.ime_caret_phys.get() {
                        apply_ime_position(hwnd, px, py, ph);
                    }
                    let flags = lparam.0 as u32;
                    if flags == 0 {
                        push(WindowEvent::ImePreedit(String::new()));
                    } else if let Some(imm) = imm32() {
                        let himc = (imm.get_context)(hwnd);
                        if himc != 0 {
                            if (flags & GCS_RESULTSTR) != 0 {
                                if let Some(res) = read_imm_string(imm, himc, GCS_RESULTSTR) {
                                    if !res.is_empty() {
                                        push(WindowEvent::ImeCommit(res));
                                    }
                                }
                            }
                            if (flags & GCS_COMPSTR) != 0 {
                                let comp = read_imm_string(imm, himc, GCS_COMPSTR)
                                    .unwrap_or_default();
                                push(WindowEvent::ImePreedit(comp));
                            } else if (flags & GCS_RESULTSTR) != 0 {
                                push(WindowEvent::ImePreedit(String::new()));
                            }
                            let _ = (imm.release_context)(hwnd, himc);
                        }
                    }
                    return LRESULT(0);
                }
                WM_IME_ENDCOMPOSITION => {
                    sink.ime_composing.set(false);
                    push(WindowEvent::ImePreedit(String::new()));
                    return LRESULT(0);
                }
                WM_IME_CHAR => {
                    // Already committed via GCS_RESULTSTR above; prevent duplicate characters.
                    return LRESULT(0);
                }
                WM_IME_NOTIFY => {
                    if matches!(
                        wparam.0,
                        IMN_OPENCANDIDATE | IMN_CHANGECANDIDATE | IMN_SETOPENSTATUS
                    ) {
                        if let Some((px, py, ph)) = sink.ime_caret_phys.get() {
                            apply_ime_position(hwnd, px, py, ph);
                        }
                    }
                }
                WM_IME_REQUEST => {
                    // Windows 11 TSF Microsoft Pinyin queries exact SCREEN caret coords via IMR_QUERYCHARPOSITION!
                    if wparam.0 == IMR_QUERYCHARPOSITION && lparam.0 != 0 {
                        if let Some((px, py, ph)) = sink.ime_caret_phys.get() {
                            let icp = lparam.0 as *mut ImeCharPosition;
                            if (*icp).dw_size as usize >= std::mem::size_of::<ImeCharPosition>() {
                                let mut pt = POINT { x: px, y: py };
                                let _ = ClientToScreen(hwnd, &mut pt);
                                let mut rc_doc = RECT::default();
                                let _ = GetWindowRect(hwnd, &mut rc_doc);
                                (*icp).pt = pt;
                                (*icp).c_line_height = ph.max(14) as u32;
                                (*icp).rc_document = rc_doc;
                                return LRESULT(1);
                            }
                        }
                    }
                }
                WM_DROPFILES => {
                    let hdrop = HDROP(wparam.0 as *mut _);
                    let mut pt = windows::Win32::Foundation::POINT::default();
                    let point = windows::Win32::UI::Shell::DragQueryPoint(hdrop, &mut pt)
                        .as_bool().then_some((pt.x as f32 / scale, pt.y as f32 / scale));
                    let paths = file_drop::paths(hdrop);
                    DragFinish(hdrop);
                    if !paths.is_empty() {
                        push(WindowEvent::DroppedFiles { paths, point });
                    }
                    return LRESULT(0);
                }
                WM_ACTIVATE => {
                    if (wparam.0 & 0xFFFF) == 0 {
                        push(WindowEvent::Deactivated);
                    }
                }
                WM_CAPTURECHANGED => {
                    push(WindowEvent::CaptureLost);
                    return LRESULT(0);
                }
                WM_CLOSE => {
                    push(WindowEvent::CloseRequested);
                    return LRESULT(0);
                }
                WM_ENDSESSION => {
                    if wparam.0 != 0 {
                        push(WindowEvent::EndSession);
                    }
                }
                WM_WTSSESSION_CHANGE => {
                    if wparam.0 == WTS_SESSION_LOCK {
                        push(WindowEvent::SessionLocked(true));
                    } else if wparam.0 == WTS_SESSION_UNLOCK {
                        push(WindowEvent::SessionLocked(false));
                    }
                }
                WM_POWERBROADCAST => {
                    if wparam.0 == PBT_APMRESUMEAUTOMATIC || wparam.0 == PBT_APMRESUMESUSPEND {
                        push(WindowEvent::PowerResume);
                    } else if wparam.0 == PBT_APMPOWERSTATUSCHANGE {
                        push(WindowEvent::PowerStatusChanged);
                    }
                }
                WM_DEVICECHANGE => {
                    if wparam.0 == DBT_DEVNODES_CHANGED
                        || wparam.0 == DBT_DEVICEARRIVAL
                        || wparam.0 == DBT_DEVICEREMOVECOMPLETE
                    {
                        push(WindowEvent::DevicesChanged);
                    }
                }
                WM_INPUT => {
                    RAW_MOUSE_MOVED.store(true, Ordering::Release);
                    let mut raw = RAWINPUT::default();
                    let mut sz = std::mem::size_of::<RAWINPUT>() as u32;
                    let hdr_sz = std::mem::size_of::<RAWINPUTHEADER>() as u32;
                    let got = GetRawInputData(
                        HRAWINPUT(lparam.0 as *mut _),
                        RID_INPUT,
                        Some(&mut raw as *mut RAWINPUT as *mut _),
                        &mut sz,
                        hdr_sz,
                    );
                    if got != u32::MAX && raw.header.dwType == 0 {
                        let flags = raw.data.mouse.Anonymous.Anonymous.usButtonFlags;
                        if (flags & RI_MOUSE_ANY_DOWN) != 0 {
                            RAW_MOUSE_CLICKED.store(true, Ordering::Release);
                        }
                    }
                    return LRESULT(0);
                }
                WM_SETTINGCHANGE => {
                    push(WindowEvent::SettingChanged);
                }
                WM_DISPLAYCHANGE => {
                    push(WindowEvent::DisplayChanged);
                }
                WM_DPICHANGED => {
                    let dpi = (wparam.0 & 0xFFFF) as u32;
                    push(WindowEvent::DisplayChanged);
                    if dpi >= 96 {
                        sink.dpi_scale.set(dpi as f32 / 96.0);
                    }
                    return LRESULT(0);
                }
                WM_APP_TRAY => {
                    let sub = (lparam.0 & 0xFFFF) as u32;
                    if sub == WM_RBUTTONUP {
                        push(WindowEvent::TrayClick { right: true });
                    } else if sub == WM_LBUTTONUP || sub == WM_LBUTTONDBLCLK {
                        push(WindowEvent::TrayClick { right: false });
                    }
                    return LRESULT(0);
                }
                _ => {}
            }
        }
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

enum SurfaceBacking {
    SwapChain {
        swap_chain: IDXGISwapChain1,
        target_bmp: ID2D1Bitmap1,
    },
    /// Single-buffered DirectComposition surface (4 bytes/pixel instead of 8 bytes/pixel!)
    /// ideal for static desktop widgets & MenuBar.
    DCompSurface {
        surface: IDCompositionSurface,
    },
}

struct SwapChainState {
    backing: SurfaceBacking,
    _dcomp_target: IDCompositionTarget,
    dcomp_visual: IDCompositionVisual,
    panel_cache: RefCell<GlassPanelCache>,
    phys_w: u32,
    phys_h: u32,
    offset_x: f32,
    offset_y: f32,
}

/// A hardware-accelerated, per-pixel transparent DirectComposition Win32 window.
/// Shares ONE singleton `ID2D1DeviceContext` + brush pools on `GpuDevice`, and hidden windows
/// drop their backing surface immediately so VRAM & RAM stay ultra-low.
pub struct ComposedWindow {
    hwnd: HWND,
    sink_ptr: *mut WindowSink,
    ole_drop: bool,
    events: Arc<Mutex<VecDeque<WindowEvent>>>,
    pub x: i32,
    pub y: i32,
    pub width: i32,  // logical DIP
    pub height: i32, // logical DIP
    pub dpi_scale: f32,
    pub visible: bool,
    pub click_through: bool,
    single_buffered: bool,
    device_lost: bool,
    topmost: bool,
    no_activate: bool,
    desktop_layer: bool,
    swap: Option<SwapChainState>,
}

impl ComposedWindow {
    pub fn new(title: &str, spec: WindowSpec) -> Result<Self> {
        let cls = register_class();
        let w_title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
        // CRITICAL: WS_EX_LAYERED MUST be combined with WS_EX_NOREDIRECTIONBITMAP so toggling
        // WS_EX_TRANSPARENT achieves true cross-process click-through on Windows 10/11!
        let mut ex = WS_EX_NOREDIRECTIONBITMAP | WS_EX_LAYERED | WS_EX_TOOLWINDOW;
        if spec.topmost {
            ex |= WS_EX_TOPMOST;
        }
        if spec.no_activate {
            ex |= WS_EX_NOACTIVATE;
        }

        let hwnd = unsafe {
            let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
            CreateWindowExW(
                ex,
                PCWSTR(cls.as_ptr()),
                PCWSTR(w_title.as_ptr()),
                WS_POPUP,
                spec.x,
                spec.y,
                spec.width.max(16),
                spec.height.max(16),
                None,
                None,
                Some(hinst),
                None,
            )
            .context("CreateWindowExW")?
        };

        let dpi = unsafe { GetDpiForWindow(hwnd) };
        let dpi_scale = if dpi >= 96 { dpi as f32 / 96.0 } else { 1.0 };

        let events = Arc::new(Mutex::new(VecDeque::with_capacity(64)));
        let sink = Box::new(WindowSink {
            queue: events.clone(),
            dpi_scale: Cell::new(dpi_scale),
            tracking_leave: Cell::new(false),
            click_through: Cell::new(false),
            no_raise_on_click: Cell::new(false),
            no_activate: spec.no_activate,
            ime_caret_phys: Cell::new(None),
            ime_composing: Cell::new(false),
            high_surrogate: Cell::new(0),
        });
        let sink_ptr = Box::into_raw(sink);

        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, sink_ptr as isize);
            // CRITICAL on Win10/11: initialize layered alpha to 255 so WS_EX_LAYERED + WS_EX_NOREDIRECTIONBITMAP
            // renders at full DirectComposition per-pixel alpha while supporting cross-process WS_EX_TRANSPARENT click-through!
            let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), 255, LWA_ALPHA);
            if spec.no_activate {
                disable_ime_for_hwnd(hwnd);
            }
            if spec.accept_drops {
                DragAcceptFiles(hwnd, true);
            }
            // Adjust initial physical size for DPI
            let pw = ((spec.width as f32) * dpi_scale).round().max(16.0) as i32;
            let ph = ((spec.height as f32) * dpi_scale).round().max(16.0) as i32;
            let _ = SetWindowPos(hwnd, None, spec.x, spec.y, pw, ph, SWP_NOZORDER | SWP_NOACTIVATE);
        }

        Ok(Self {
            hwnd,
            sink_ptr,
            ole_drop: false,
            events,
            x: spec.x,
            y: spec.y,
            width: spec.width.max(16),
            height: spec.height.max(16),
            dpi_scale,
            visible: false,
            click_through: false,
            single_buffered: false,
            device_lost: false,
            topmost: spec.topmost,
            no_activate: spec.no_activate,
            desktop_layer: spec.desktop_layer,
            swap: None,
        })
    }

    /// Switches this window to a single-buffered `IDCompositionSurface` (4 bytes/pixel vs 8 bytes/pixel)
    /// for static panels like Desktop Widgets and MenuBar.
    pub fn set_single_buffered(&mut self, enabled: bool) {
        if self.single_buffered != enabled {
            self.single_buffered = enabled;
            if self.swap.take().is_some() {
                DCOMP_NEEDS_COMMIT.store(true, Ordering::Release);
            }
        }
    }

    pub fn hwnd(&self) -> HWND {
        self.hwnd
    }

    pub fn hwnd_isize(&self) -> isize {
        self.hwnd.0 as isize
    }

    /// Makes an isolated QA surface discoverable by native window inspection tools.
    pub fn expose_test_window(&self) {
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::{GetWindowLongPtrW, WS_EX_APPWINDOW};
            let style = GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE,
                (style & !(WS_EX_TOOLWINDOW.0 as isize)) | WS_EX_APPWINDOW.0 as isize);
        }
    }

    pub fn set_capture(&self) {
        unsafe {
            let _ = SetCapture(self.hwnd);
        }
    }

    pub fn release_capture(&self) {
        unsafe {
            let _ = ReleaseCapture();
        }
    }

    /// Prevents mouse clicks on this window from activating or raising it in Z-order
    /// (`WM_MOUSEACTIVATE => MA_NOACTIVATE`), while still delivering `PointerDown`/`PointerUp`
    /// normally! Eliminates 1-frame Z-order flashes when clicking HUD controls behind mounted real windows.
    pub fn set_no_raise_on_click(&self, enabled: bool) {
        unsafe {
            if !self.sink_ptr.is_null() {
                (*self.sink_ptr).no_raise_on_click.set(enabled);
            }
        }
    }

    /// Explicitly claims keyboard focus for inline typing (e.g. clicking Stage Wall's search bar).
    pub fn focus_for_typing(&self) {
        unsafe {
            let _ = SetForegroundWindow(self.hwnd);
            let _ = SetFocus(Some(self.hwnd));
        }
    }

    /// Updates the exact logical caret anchor `(x, y, line_h)` for Chinese/CJK IME composition
    /// and candidate windows, immediately syncing IMM32 + TSF + Win32 caret coordinates.
    pub fn set_ime_caret(&mut self, logical_x: f32, logical_y: f32, logical_line_h: f32) {
        let scale = self.dpi_scale.max(0.5);
        let px = (logical_x * scale).round().max(0.0) as i32;
        let py = (logical_y * scale).round().max(0.0) as i32;
        let ph = (logical_line_h * scale).round().max(14.0) as i32;
        unsafe {
            if !self.sink_ptr.is_null() {
                let sink = &*self.sink_ptr;
                let prev = sink.ime_caret_phys.get();
                sink.ime_caret_phys.set(Some((px, py, ph)));
                if prev != Some((px, py, ph)) {
                    apply_ime_position(self.hwnd, px, py, ph);
                }
            }
        }
    }

    /// Clears any active IME caret anchor (e.g. when closing a dialog or unfocused).
    pub fn clear_ime_caret(&mut self) {
        unsafe {
            if !self.sink_ptr.is_null() {
                (*self.sink_ptr).ime_caret_phys.set(None);
            }
        }
    }

    /// Commits any in-progress IME composition string cleanly when switching input fields or closing.
    pub fn finish_ime_composition(&self) {
        if let Some(imm) = imm32() {
            unsafe {
                let himc = (imm.get_context)(self.hwnd);
                if himc != 0 {
                    let _ = (imm.notify_ime)(himc, NI_COMPOSITIONSTR, CPS_COMPLETE, 0);
                    let _ = (imm.release_context)(self.hwnd, himc);
                }
            }
        }
    }

    /// OLE supplies enter/leave feedback. WM_DROPFILES remains the legacy fallback.
    pub fn enable_file_drag_feedback(&mut self) {
        if !self.ole_drop {
            self.ole_drop = file_drop::register(self.hwnd, self.events.clone());
        }
    }

    pub fn drain_events(&self) -> Vec<WindowEvent> {
        let mut q = self.events.lock();
        q.drain(..).collect()
    }

    /// Queries the window's live per-monitor DPI (e.g. after switching 4K scaling 150% <-> 200%
    /// or returning from a fullscreen game) and updates HWND + Direct2D swapchain buffers cleanly.
    pub fn refresh_dpi_scale(&mut self) -> bool {
        let dpi = unsafe { GetDpiForWindow(self.hwnd) };
        let new_scale = if dpi >= 96 { dpi as f32 / 96.0 } else { 1.0 };
        if (new_scale - self.dpi_scale).abs() <= 0.001 {
            return false;
        }
        self.dpi_scale = new_scale;
        unsafe {
            if !self.sink_ptr.is_null() {
                (*self.sink_ptr).dpi_scale.set(new_scale);
            }
        }
        let pw = ((self.width as f32) * self.dpi_scale).round().max(16.0) as i32;
        let ph = ((self.height as f32) * self.dpi_scale).round().max(16.0) as i32;
        unsafe {
            let _ = SetWindowPos(
                self.hwnd,
                None,
                self.x,
                self.y,
                pw,
                ph,
                SWP_NOZORDER | SWP_NOACTIVATE | SWP_NOMOVE,
            );
        }
        if self.swap.is_some() {
            self.resize_swapchain_in_place(pw as u32, ph as u32);
        }
        true
    }

    pub fn set_bounds(&mut self, x: i32, y: i32, logical_w: i32, logical_h: i32) {
        let logical_w = logical_w.max(16);
        let logical_h = logical_h.max(16);
        let size_changed = logical_w != self.width || logical_h != self.height;
        let pos_changed = x != self.x || y != self.y;
        self.x = x;
        self.y = y;
        self.width = logical_w;
        self.height = logical_h;

        if !size_changed && !pos_changed {
            return;
        }
        let pw = ((logical_w as f32) * self.dpi_scale).round().max(16.0) as i32;
        let ph = ((logical_h as f32) * self.dpi_scale).round().max(16.0) as i32;
        unsafe {
            let mut flags = SWP_NOZORDER | SWP_NOACTIVATE;
            if !size_changed {
                flags |= SWP_NOSIZE;
            }
            if !pos_changed {
                flags |= SWP_NOMOVE;
            }
            let _ = SetWindowPos(self.hwnd, None, x, y, pw, ph, flags);
        }
        if size_changed {
            // Resize swapchain buffers IN PLACE (without destroying IDCompositionTarget) -> ZERO flicker!
            let upw = pw as u32;
            let uph = ph as u32;
            let needs_resize = self
                .swap
                .as_ref()
                .is_some_and(|sc| sc.phys_w != upw || sc.phys_h != uph);
            if needs_resize {
                self.resize_swapchain_in_place(upw, uph);
            }
        }
    }

    fn resize_swapchain_in_place(&mut self, _phys_w: u32, _phys_h: u32) {
        // Defer buffer recreation/resize to `ensure_surface(gpu)` on next render where `gpu` is available;
        // for swapchains we resize in-place inside `ensure_surface(gpu)` without destroying `dcomp_target`!
        if let Some(ref mut sc) = self.swap {
            sc.panel_cache.borrow_mut().clear();
        }
    }

    /// The shell can hide or minimize a widget without changing our requested visibility.
    /// Restore its normal bounds without activating it, then let the caller re-anchor and repaint.
    pub fn restore_desktop_visibility(&self) -> bool {
        if !self.desktop_layer || !self.visible {
            return false;
        }
        unsafe {
            let visible = IsWindowVisible(self.hwnd).as_bool();
            let restore = !visible || IsIconic(self.hwnd).as_bool();
            if restore {
                if visible {
                    // Hide the minimized icon first so restoring it cannot take focus.
                    let _ = ShowWindow(self.hwnd, SW_HIDE);
                }
                let _ = ShowWindow(self.hwnd, SW_SHOWNOACTIVATE);
                if !IsWindowVisible(self.hwnd).as_bool() || IsIconic(self.hwnd).as_bool() {
                    return false;
                }
            }

            // Show Desktop can clear IsIconic but leave the minimized icon's rectangle.
            // set_bounds would skip this repair because our cached layout hasn't changed.
            let expected = self.screen_rect();
            let mut actual = RECT::default();
            if GetWindowRect(self.hwnd, &mut actual).is_ok() && actual != expected {
                return SetWindowPos(
                    self.hwnd,
                    None,
                    expected.left,
                    expected.top,
                    expected.right - expected.left,
                    expected.bottom - expected.top,
                    SWP_NOACTIVATE | SWP_NOZORDER,
                )
                .is_ok();
            }
            restore
        }
    }

    pub fn show(&mut self) {
        if self.visible {
            return;
        }
        self.visible = true;
        unsafe {
            let z = if self.desktop_layer {
                HWND_BOTTOM
            } else if self.topmost {
                HWND_TOPMOST
            } else {
                HWND_NOTOPMOST
            };
            let mut flags = SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW;
            if self.no_activate {
                flags |= SWP_NOACTIVATE;
            }
            let _ = SetWindowPos(self.hwnd, Some(z), 0, 0, 0, 0, flags);
            let _ = ShowWindow(
                self.hwnd,
                if self.no_activate {
                    SW_SHOWNOACTIVATE
                } else {
                    SW_SHOW
                },
            );
        }
    }

    /// Reliably restores and raises an interactive window to the top of the Z-order & foreground
    /// even when `self.visible` was already `true` behind another application window!
    pub fn bring_to_front(&mut self) {
        self.visible = true;
        unsafe {
            let z = if self.topmost { HWND_TOPMOST } else { HWND_TOP };
            // This window belongs to the UI thread. A posted restore can run after
            // a click in the same frame already minimized or closed the window.
            let cmd = if IsIconic(self.hwnd).as_bool() {
                SW_RESTORE
            } else {
                SW_SHOW
            };
            let _ = ShowWindow(self.hwnd, cmd);
            let _ = SetWindowPos(
                self.hwnd,
                Some(z),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW,
            );
            let _ = BringWindowToTop(self.hwnd);
            let _ = SetForegroundWindow(self.hwnd);
            let _ = SetFocus(Some(self.hwnd));
        }
    }

    pub fn hide_and_release(&mut self) {
        if !self.visible && self.swap.is_none() {
            return;
        }
        if !self.no_activate {
            self.finish_ime_composition();
            self.clear_ime_caret();
        }
        if self.visible {
            self.visible = false;
            unsafe {
                let _ = ShowWindow(self.hwnd, SW_HIDE);
            }
        }
        // Release GPU swapchain immediately so hidden popovers consume 0 VRAM!
        if self.swap.take().is_some() {
            DCOMP_NEEDS_COMMIT.store(true, Ordering::Release);
        }
    }

    /// Drops the swapchain & DComp bindings (e.g. after a DXGI device-lost / TDR reset)
    /// while preserving logical bounds and visibility state so the next render rebuilds cleanly.
    pub fn drop_gpu_resources(&mut self) {
        if self.swap.take().is_some() {
            DCOMP_NEEDS_COMMIT.store(true, Ordering::Release);
        }
        self.device_lost = false;
    }

    pub fn take_device_lost(&mut self) -> bool {
        std::mem::take(&mut self.device_lost)
    }

    /// Translates this window's DirectComposition visual in hardware (0.00ms D2D redraw!)
    /// for silky 180Hz Dock/MenuBar slide-in/slide-out animations.
    pub fn set_visual_offset(&mut self, dx_logical: f32, dy_logical: f32) -> bool {
        let Some(sc) = self.swap.as_mut() else {
            return false;
        };
        let scale = self.dpi_scale.max(0.5);
        let px = (dx_logical * scale).round();
        let py = (dy_logical * scale).round();
        if (sc.offset_x - px).abs() < 0.01 && (sc.offset_y - py).abs() < 0.01 {
            return true;
        }
        unsafe {
            let _ = sc.dcomp_visual.SetOffsetX2(px);
            let _ = sc.dcomp_visual.SetOffsetY2(py);
        }
        sc.offset_x = px;
        sc.offset_y = py;
        DCOMP_NEEDS_COMMIT.store(true, Ordering::Release);
        true
    }

    pub fn has_live_surface(&self) -> bool {
        self.swap.is_some()
    }

    pub fn set_click_through(&mut self, enabled: bool) {
        if self.click_through == enabled {
            return;
        }
        self.click_through = enabled;
        unsafe {
            if !self.sink_ptr.is_null() {
                (*self.sink_ptr).click_through.set(enabled);
            }
            let cur = WINDOW_EX_STYLE(GetWindowLongPtrW(self.hwnd, GWL_EXSTYLE) as u32);
            let next = if enabled {
                cur | WS_EX_LAYERED | WS_EX_TRANSPARENT
            } else {
                WINDOW_EX_STYLE((cur.0 | WS_EX_LAYERED.0) & !WS_EX_TRANSPARENT.0)
            };
            SetWindowLongPtrW(self.hwnd, GWL_EXSTYLE, next.0 as isize);
            // Flush DWM's cached extended-style hit-test state immediately so click-through
            // transitions NEVER stay stale over underlying app titlebar/caption buttons!
            let _ = SetWindowPos(
                self.hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_FRAMECHANGED,
            );
        }
    }

    /// Enables or disables Win10/11 native DWM blur-behind (`SetWindowCompositionAttribute`).
    pub fn set_native_blur(&self, enable: bool, dark: bool) {
        unsafe {
            let dll: Vec<u16> = "user32.dll\0".encode_utf16().collect();
            let Ok(hmod) = GetModuleHandleW(PCWSTR(dll.as_ptr())) else {
                return;
            };
            let Some(proc) = GetProcAddress(hmod, PCSTR(b"SetWindowCompositionAttribute\0".as_ptr()))
            else {
                return;
            };
            let func: FnSetWindowCompositionAttribute = std::mem::transmute(proc);
            let mut policy = AccentPolicy {
                accent_state: if enable { 3 } else { 0 }, // ACCENT_ENABLE_BLURBEHIND = 3
                accent_flags: 2,
                gradient_color: if dark { 0x661C1C22 } else { 0x66F6F7FC },
                animation_id: 0,
            };
            let mut data = WindowCompositionAttribData {
                attrib: 19, // WCA_ACCENT_POLICY
                pv_data: &mut policy,
                cb_data: std::mem::size_of::<AccentPolicy>(),
            };
            func(self.hwnd, &mut data);
        }
    }

    fn ensure_swapchain(&mut self, gpu: &GpuDevice) -> Result<()> {
        let phys_w = ((self.width as f32) * self.dpi_scale).round().max(16.0) as u32;
        let phys_h = ((self.height as f32) * self.dpi_scale).round().max(16.0) as u32;

        if let Some(ref sc) = self.swap {
            if sc.phys_w == phys_w && sc.phys_h == phys_h {
                return Ok(());
            }
        }

        // In-place zero-flicker resize when we already hold a DComp target + visual!
        if let Some(mut sc) = self.swap.take() {
            sc.panel_cache.borrow_mut().clear();
            let resized_backing = unsafe {
                match sc.backing {
                    SurfaceBacking::SwapChain {
                        swap_chain,
                        target_bmp,
                    } => {
                        gpu.render_ctx.SetTarget(None);
                        drop(target_bmp);
                        if swap_chain
                            .ResizeBuffers(
                                2,
                                phys_w,
                                phys_h,
                                DXGI_FORMAT_B8G8R8A8_UNORM,
                                windows::Win32::Graphics::Dxgi::DXGI_SWAP_CHAIN_FLAG(0),
                            )
                            .is_ok()
                        {
                            let bmp_props = D2D1_BITMAP_PROPERTIES1 {
                                pixelFormat: D2D1_PIXEL_FORMAT {
                                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                                },
                                dpiX: 96.0 * self.dpi_scale,
                                dpiY: 96.0 * self.dpi_scale,
                                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET
                                    | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                                ..Default::default()
                            };
                            swap_chain
                                .GetBuffer::<IDXGISurface>(0)
                                .ok()
                                .and_then(|surface| {
                                    gpu.render_ctx
                                        .CreateBitmapFromDxgiSurface(&surface, Some(&bmp_props))
                                        .ok()
                                })
                                .map(|new_bmp| SurfaceBacking::SwapChain {
                                    swap_chain,
                                    target_bmp: new_bmp,
                                })
                        } else {
                            None
                        }
                    }
                    SurfaceBacking::DCompSurface { surface: _ } => gpu
                        .dcomp_device
                        .CreateSurface(
                            phys_w,
                            phys_h,
                            DXGI_FORMAT_B8G8R8A8_UNORM,
                            DXGI_ALPHA_MODE_PREMULTIPLIED,
                        )
                        .ok()
                        .and_then(|new_surf| {
                            sc.dcomp_visual.SetContent(&new_surf).ok()?;
                            Some(SurfaceBacking::DCompSurface { surface: new_surf })
                        }),
                }
            };
            if let Some(backing) = resized_backing {
                sc.backing = backing;
                sc.phys_w = phys_w;
                sc.phys_h = phys_h;
                self.swap = Some(sc);
                return Ok(());
            }
        }

        unsafe {
            // Use topmost=false so Windows DWM live thumbnails (DwmRegisterThumbnail) compose
            // crisply ABOVE our DirectComposition card frame instead of being hidden behind it!
            let dcomp_target = gpu
                .dcomp_device
                .CreateTargetForHwnd(self.hwnd, false)
                .context("CreateTargetForHwnd")?;
            let dcomp_visual = gpu.dcomp_device.CreateVisual().context("CreateVisual")?;

            let backing = if self.single_buffered {
                let surface = gpu
                    .dcomp_device
                    .CreateSurface(
                        phys_w,
                        phys_h,
                        DXGI_FORMAT_B8G8R8A8_UNORM,
                        DXGI_ALPHA_MODE_PREMULTIPLIED,
                    )
                    .context("CreateSurface (single-buffered)")?;
                dcomp_visual.SetContent(&surface)?;
                SurfaceBacking::DCompSurface { surface }
            } else {
                let desc = DXGI_SWAP_CHAIN_DESC1 {
                    Width: phys_w,
                    Height: phys_h,
                    Format: DXGI_FORMAT_B8G8R8A8_UNORM,
                    Stereo: false.into(),
                    SampleDesc: DXGI_SAMPLE_DESC { Count: 1, Quality: 0 },
                    BufferUsage: DXGI_USAGE_RENDER_TARGET_OUTPUT,
                    BufferCount: 2,
                    Scaling: DXGI_SCALING_STRETCH,
                    SwapEffect: DXGI_SWAP_EFFECT_FLIP_DISCARD,
                    AlphaMode: DXGI_ALPHA_MODE_PREMULTIPLIED,
                    Flags: 0,
                };
                let swap_chain = gpu
                    .dxgi_factory
                    .CreateSwapChainForComposition(&gpu.dxgi_device, &desc, None)
                    .context("CreateSwapChainForComposition")?;
                dcomp_visual.SetContent(&swap_chain)?;
                let surface: IDXGISurface = swap_chain.GetBuffer(0)?;
                let bmp_props = D2D1_BITMAP_PROPERTIES1 {
                    pixelFormat: D2D1_PIXEL_FORMAT {
                        format: DXGI_FORMAT_B8G8R8A8_UNORM,
                        alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                    },
                    dpiX: 96.0 * self.dpi_scale,
                    dpiY: 96.0 * self.dpi_scale,
                    bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                    ..Default::default()
                };
                let target_bmp = gpu
                    .render_ctx
                    .CreateBitmapFromDxgiSurface(&surface, Some(&bmp_props))?;
                SurfaceBacking::SwapChain {
                    swap_chain,
                    target_bmp,
                }
            };
            dcomp_target.SetRoot(&dcomp_visual)?;

            self.swap = Some(SwapChainState {
                backing,
                _dcomp_target: dcomp_target,
                dcomp_visual,
                panel_cache: RefCell::new(GlassPanelCache::default()),
                phys_w,
                phys_h,
                offset_x: 0.0,
                offset_y: 0.0,
            });
            Ok(())
        }
    }

    /// Renders a frame onto this DirectComposition window using the shared singleton `ID2D1DeviceContext`.
    pub fn render<F>(&mut self, gpu: &GpuDevice, draw_fn: F) -> Result<()>
    where
        F: FnOnce(&mut GlassCanvas<'_>),
    {
        if !self.visible {
            return Ok(());
        }
        self.ensure_swapchain(gpu)?;
        let sc = self.swap.as_ref().ok_or_else(|| anyhow!("missing surface"))?;
        let scale = self.dpi_scale.max(0.5);
        let win_log_x = self.x as f32 / scale;
        let win_log_y = self.y as f32 / scale;
        let mut drop_surface = false;

        unsafe {
            match &sc.backing {
                SurfaceBacking::SwapChain {
                    swap_chain,
                    target_bmp,
                } => {
                    gpu.render_ctx.SetTarget(target_bmp);
                    gpu.render_ctx.SetDpi(96.0 * scale, 96.0 * scale);
                    gpu.render_ctx.SetTransform(&Matrix3x2::identity());
                    gpu.render_ctx.BeginDraw();
                    let mut canvas = GlassCanvas::new(
                        gpu,
                        &gpu.render_ctx,
                        &gpu.solid_brush,
                        &gpu.grad_cache,
                        &gpu.noise_brush,
                        &gpu.wall_brush,
                        &sc.panel_cache,
                        scale,
                        win_log_x,
                        win_log_y,
                        self.width as f32,
                        self.height as f32,
                    );
                    canvas.clear_transparent();
                    draw_fn(&mut canvas);
                    let end_res = gpu.render_ctx.EndDraw(None, None);
                    gpu.render_ctx.SetTarget(None);
                    if let Err(err) = end_res {
                        let hr = err.code().0;
                        if hr == D2DERR_RECREATE_TARGET_HR
                            || hr == DXGI_ERROR_DEVICE_REMOVED_HR
                            || hr == DXGI_ERROR_DEVICE_RESET_HR
                        {
                            self.device_lost = true;
                        }
                        drop_surface = true;
                    } else {
                        let pres_hr = swap_chain.Present(0, DXGI_PRESENT(0));
                        if pres_hr.0 == DXGI_ERROR_DEVICE_REMOVED_HR
                            || pres_hr.0 == DXGI_ERROR_DEVICE_RESET_HR
                        {
                            self.device_lost = true;
                            drop_surface = true;
                        }
                    }
                }
                SurfaceBacking::DCompSurface { surface } => {
                    let mut update_offset = POINT::default();
                    let begin_res: windows::core::Result<IDXGISurface> =
                        surface.BeginDraw(None, &mut update_offset);
                    match begin_res {
                        Ok(dxgi_surf) => {
                            let bmp_props = D2D1_BITMAP_PROPERTIES1 {
                                pixelFormat: D2D1_PIXEL_FORMAT {
                                    format: DXGI_FORMAT_B8G8R8A8_UNORM,
                                    alphaMode: D2D1_ALPHA_MODE_PREMULTIPLIED,
                                },
                                dpiX: 96.0 * scale,
                                dpiY: 96.0 * scale,
                                bitmapOptions: D2D1_BITMAP_OPTIONS_TARGET
                                    | D2D1_BITMAP_OPTIONS_CANNOT_DRAW,
                                ..Default::default()
                            };
                            if let Ok(target_bmp) = gpu
                                .render_ctx
                                .CreateBitmapFromDxgiSurface(&dxgi_surf, Some(&bmp_props))
                            {
                                gpu.render_ctx.SetTarget(&target_bmp);
                                gpu.render_ctx.SetDpi(96.0 * scale, 96.0 * scale);
                                gpu.render_ctx.BeginDraw();
                                let off_x = update_offset.x as f32 / scale;
                                let off_y = update_offset.y as f32 / scale;
                                gpu.render_ctx
                                    .SetTransform(&Matrix3x2::translation(off_x, off_y));
                                // Clip strictly to our window's logical bounds inside DComp's shared atlas!
                                let clip = D2D_RECT_F {
                                    left: 0.0,
                                    top: 0.0,
                                    right: self.width as f32,
                                    bottom: self.height as f32,
                                };
                                gpu.render_ctx
                                    .PushAxisAlignedClip(&clip, D2D1_ANTIALIAS_MODE_ALIASED);
                                let mut canvas = GlassCanvas::new(
                                    gpu,
                                    &gpu.render_ctx,
                                    &gpu.solid_brush,
                                    &gpu.grad_cache,
                                    &gpu.noise_brush,
                                    &gpu.wall_brush,
                                    &sc.panel_cache,
                                    scale,
                                    win_log_x,
                                    win_log_y,
                                    self.width as f32,
                                    self.height as f32,
                                );
                                canvas.clear_transparent();
                                draw_fn(&mut canvas);
                                gpu.render_ctx.PopAxisAlignedClip();
                                gpu.render_ctx.SetTransform(&Matrix3x2::identity());
                                let end_res = gpu.render_ctx.EndDraw(None, None);
                                gpu.render_ctx.SetTarget(None);
                                drop(target_bmp);
                                drop(dxgi_surf);
                                let surf_end = surface.EndDraw();
                                if let Err(err) = end_res.and(surf_end) {
                                    let hr = err.code().0;
                                    if hr == D2DERR_RECREATE_TARGET_HR
                                        || hr == DXGI_ERROR_DEVICE_REMOVED_HR
                                        || hr == DXGI_ERROR_DEVICE_RESET_HR
                                    {
                                        self.device_lost = true;
                                    }
                                    drop_surface = true;
                                }
                            } else {
                                drop(dxgi_surf);
                                let _ = surface.EndDraw();
                                drop_surface = true;
                            }
                        }
                        Err(err) => {
                            let hr = err.code().0;
                            if hr == DXGI_ERROR_DEVICE_REMOVED_HR
                                || hr == DXGI_ERROR_DEVICE_RESET_HR
                            {
                                self.device_lost = true;
                            }
                            drop_surface = true;
                        }
                    }
                }
            }
        }
        if drop_surface {
            self.swap = None;
        }
        Ok(())
    }

    pub fn screen_rect(&self) -> RECT {
        RECT {
            left: self.x,
            top: self.y,
            right: self.x + ((self.width as f32) * self.dpi_scale).round() as i32,
            bottom: self.y + ((self.height as f32) * self.dpi_scale).round() as i32,
        }
    }
}

impl Drop for ComposedWindow {
    fn drop(&mut self) {
        self.swap = None;
        unsafe {
            if self.ole_drop {
                file_drop::unregister(self.hwnd);
            }
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
            if !self.sink_ptr.is_null() {
                drop(Box::from_raw(self.sink_ptr));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn win32_ime_struct_layouts_match_imm_abi() {
        assert_eq!(std::mem::size_of::<CompositionForm>(), 28);
        assert_eq!(std::mem::size_of::<CandidateForm>(), 32);
        assert_eq!(std::mem::size_of::<ImeCharPosition>(), 36);
        // Ensure ISC_SHOWUICOMPOSITIONWINDOW mask clears ONLY bit 31 on 64-bit LPARAM
        let all_ones = !0isize;
        let filtered = all_ones & !ISC_SHOWUICOMPOSITIONWINDOW;
        assert_eq!((filtered as u64) & 0xFFFF_FFFF, 0x7FFF_FFFF);
        assert_eq!((filtered as u64) >> 32, 0xFFFF_FFFF);
    }

    #[test]
    fn visible_widget_with_minimized_bounds_recovers_without_taking_focus() -> anyhow::Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::GetForegroundWindow;

        let mut win = ComposedWindow::new(
            "MacDesk Widget Bounds Test",
            WindowSpec {
                x: 120,
                y: 160,
                width: 180,
                height: 170,
                topmost: false,
                no_activate: true,
                accept_drops: false,
                desktop_layer: true,
            },
        )?;
        win.show();
        let hwnd = win.hwnd();
        let expected = win.screen_rect();
        unsafe {
            // The shell can clear IsIconic before it restores the normal rectangle.
            SetWindowPos(hwnd, None, 0, 1012, 160, 28, SWP_NOACTIVATE | SWP_NOZORDER)?;
            assert!(IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool());
            let mut actual = RECT::default();
            GetWindowRect(hwnd, &mut actual)?;
            assert_ne!(actual, expected);
            assert!(win.restore_desktop_visibility());
            GetWindowRect(hwnd, &mut actual)?;
            assert_eq!(actual, expected);
            assert_ne!(GetForegroundWindow(), hwnd);
            assert!(!win.restore_desktop_visibility());
        }
        Ok(())
    }

    #[test]
    fn hiding_a_just_raised_window_survives_the_next_message_pump() {
        use windows::Win32::UI::WindowsAndMessaging::{
            DispatchMessageW, MSG, PM_REMOVE, PeekMessageW, SW_SHOWMINNOACTIVE,
        };
        let mut win = ComposedWindow::new(
            "MacDesk Preferences Visibility Test",
            WindowSpec {
                x: -32000,
                y: -32000,
                width: 180,
                height: 120,
                topmost: false,
                no_activate: false,
                accept_drops: false,
                desktop_layer: false,
            },
        )
        .expect("create window");
        let hwnd = win.hwnd();
        unsafe {
            let pump = || {
                let mut msg = MSG::default();
                while PeekMessageW(&mut msg, Some(hwnd), 0, 0, PM_REMOVE).as_bool() {
                    DispatchMessageW(&msg);
                }
            };
            // Clicking minimize on an inactive window raises it and hides it in the same frame.
            win.bring_to_front();
            pump();
            win.bring_to_front();
            win.hide_and_release();
            assert!(!IsWindowVisible(hwnd).as_bool());
            pump();
            assert!(
                !IsWindowVisible(hwnd).as_bool(),
                "a queued restore undid the minimize"
            );
            let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
            assert!(IsIconic(hwnd).as_bool());
            win.bring_to_front();
            assert!(IsWindowVisible(hwnd).as_bool() && !IsIconic(hwnd).as_bool());
        }
    }

    #[test]
    fn single_buffered_dcomp_surface_renders_and_offsets_on_warp() {
        let gpu = GpuDevice::new_with_mode(crate::device::RendererMode::Warp).expect("WARP GPU");
        let mut win = ComposedWindow::new(
            "MacDesk Surface UnitTest",
            WindowSpec {
                x: -32000,
                y: -32000,
                width: 180,
                height: 120,
                topmost: false,
                no_activate: true,
                accept_drops: false,
                desktop_layer: false,
            },
        )
        .expect("create window");
        win.set_single_buffered(true);
        win.visible = true;
        win.render(&gpu, |c| {
            c.fill_rounded_rect(
                crate::canvas::RectF::new(8.0, 8.0, 160.0, 100.0),
                16.0,
                crate::theme::Color::rgba(0.2, 0.5, 0.9, 0.8),
            );
        })
        .expect("single-buffered DCompSurface render");
        assert!(win.has_live_surface());
        assert!(win.set_visual_offset(0.0, -24.0));
        gpu.commit_composition();
        win.hide_and_release();
        assert!(!win.has_live_surface());
    }
}
