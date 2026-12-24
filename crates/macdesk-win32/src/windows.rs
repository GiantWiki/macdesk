use crate::util::{
    friendly_app_name, from_wide_slice, get_current_wallpaper_path, hwnd_from_isize, hwnd_to_isize,
    is_os_dark_mode, set_os_dark_mode, to_wide,
};
use macdesk_core::config::OriginalSystemSnapshot;
use macdesk_core::dock_metrics::{evaluate_window_coverage, ScreenRect};
use macdesk_core::state::WindowInfo;
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet, VecDeque};
use std::sync::atomic::{AtomicBool, AtomicIsize, AtomicU32, Ordering};
use std::sync::OnceLock;
use windows::core::{BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::{
    CloseHandle, ERROR_SUCCESS, FILETIME, HANDLE, HINSTANCE, HWND, LPARAM, LRESULT, POINT,
    PROPERTYKEY, RECT, WPARAM,
};
use windows::Win32::Storage::Packaging::Appx::GetApplicationUserModelId;
use windows::Win32::System::Com::{CoInitializeEx, CoTaskMemFree, CoUninitialize, COINIT_APARTMENTTHREADED};
use windows::Win32::System::Com::StructuredStorage::{PropVariantClear, PropVariantToStringAlloc};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DwmSetWindowAttribute, DWMWA_CLOAKED, DWMWA_EXTENDED_FRAME_BOUNDS,
    DWMWA_TRANSITIONS_FORCEDISABLED,
};
use windows::Win32::Graphics::Gdi::{
    BitBlt, CreateCompatibleDC, CreateDIBSection, CreateRectRgn, DeleteDC, DeleteObject, GetDC,
    EnumDisplayMonitors, EnumDisplaySettingsW, GetMonitorInfoW, MonitorFromPoint, MonitorFromRect,
    MonitorFromWindow, RedrawWindow,
    ReleaseDC, SelectObject, GetWindowRgn, SetWindowRgn, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
    DEVMODEW, ENUM_CURRENT_SETTINGS, HDC, HMONITOR, MONITORINFO, MONITORINFOEXW,
    MONITOR_DEFAULTTONEAREST, MONITOR_DEFAULTTONULL, MONITOR_DEFAULTTOPRIMARY, RDW_ALLCHILDREN, RDW_ERASE, RDW_FRAME,
    RDW_INVALIDATE, NULLREGION, SRCCOPY,
};
use windows::Win32::UI::ColorSystem::SetDeviceGammaRamp;
use windows::Win32::Security::{
    GetTokenInformation, TokenElevation, TOKEN_ELEVATION, TOKEN_QUERY,
};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Power::{
    SetSuspendState, SetThreadExecutionState, ES_CONTINUOUS, ES_DISPLAY_REQUIRED,
    ES_SYSTEM_REQUIRED,
};
use windows::Win32::System::Registry::{
    RegCloseKey, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_LOCAL_MACHINE, KEY_READ,
};
use windows::Win32::System::Shutdown::{
    ExitWindowsEx, LockWorkStation, EWX_REBOOT, EWX_SHUTDOWN, SHTDN_REASON_MAJOR_OTHER,
};
use windows::Win32::System::Threading::{
    AttachThreadInput, GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId,
    GetProcessTimes, OpenProcess, OpenProcessToken, QueryFullProcessImageNameW, SetEvent,
    PROCESS_NAME_WIN32, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    keybd_event, GetAsyncKeyState, KEYBD_EVENT_FLAGS, KEYEVENTF_KEYUP, VK_D, VK_LBUTTON,
    VK_LWIN, VK_MBUTTON, VK_RBUTTON,
};
use windows::Win32::UI::Shell::{
    SHAppBarMessage, SHQueryUserNotificationState, ShellExecuteW, ABE_BOTTOM, ABE_TOP,
    ABM_GETSTATE, ABM_NEW, ABM_QUERYPOS, ABM_REMOVE, ABM_SETPOS, ABM_SETSTATE, ABS_AUTOHIDE,
    APPBARDATA, QUNS_RUNNING_D3D_FULL_SCREEN,
};
use windows::Win32::UI::Shell::PropertiesSystem::{IPropertyStore, SHGetPropertyStoreForWindow};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, BringWindowToTop, CreateWindowExW, DefWindowProcW,
    DeregisterShellHookWindow, DestroyWindow, DispatchMessageW, EnumChildWindows, EnumWindows, FindWindowExW,
    FindWindowW, GetAncestor, GetClassNameW, GetForegroundWindow, GetLastActivePopup,
    GetTopWindow,
    GetLayeredWindowAttributes, GetMessageW, GetWindow, GetWindowLongPtrW, GetWindowPlacement,
    GetWindowRect, GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsHungAppWindow,
    IsIconic, IsWindow, IsWindowVisible, IsZoomed, OpenIcon, PostMessageW, PostThreadMessageW,
    RegisterClassW, RegisterShellHookWindow, RegisterWindowMessageW, SendMessageTimeoutW,
    SetForegroundWindow, SetWindowPlacement, SetWindowPos, ShowWindow, ShowWindowAsync,
    SystemParametersInfoW, TranslateMessage, ASFW_ANY,
    EVENT_OBJECT_LOCATIONCHANGE, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
    EVENT_SYSTEM_MINIMIZESTART, EVENT_SYSTEM_MOVESIZEEND, EVENT_SYSTEM_MOVESIZESTART, GA_ROOTOWNER,
    GWL_EXSTYLE, GWL_STYLE, GW_HWNDNEXT, GW_HWNDPREV, GW_OWNER, HSHELL_REDRAW,
    HSHELL_WINDOWACTIVATED, HSHELL_WINDOWCREATED, HSHELL_WINDOWDESTROYED,
    HWND_NOTOPMOST, HWND_TOP, HWND_TOPMOST, LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, MSG,
    SC_RESTORE, SMTO_ABORTIFHUNG, SPIF_SENDCHANGE, SPI_SETWORKAREA, SWP_ASYNCWINDOWPOS,
    SWP_FRAMECHANGED, SWP_NOACTIVATE, SWP_NOMOVE, SWP_NOSIZE, SWP_NOZORDER, SWP_SHOWWINDOW,
    SW_HIDE, SW_MAXIMIZE, SW_MINIMIZE, SW_RESTORE, SW_SHOW, SW_SHOWMAXIMIZED, SW_SHOWMINNOACTIVE,
    SW_SHOWNOACTIVATE, SW_SHOWNORMAL, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS, WINDOWPLACEMENT,
    WINDOW_EX_STYLE, WINEVENT_OUTOFCONTEXT, WINEVENT_SKIPOWNPROCESS, WM_CLOSE, WM_COMMAND, WM_QUIT,
    WM_SETTINGCHANGE, WM_SYSCOMMAND, WM_USER, WNDCLASSW, WS_CAPTION, WS_CHILD, WS_EX_APPWINDOW,
    WS_EX_LAYERED, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TOPMOST, WS_EX_TRANSPARENT, WS_POPUP,
    WPF_RESTORETOMAXIMIZED, WS_SYSMENU, WS_THICKFRAME,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SnapLayout {
    Left,
    Right,
    Top,
    Bottom,
    Center,
    Maximize,
}

#[derive(Debug, Clone)]
pub struct WindowScanResult {
    pub windows: Vec<WindowInfo>,
    /// A visible window was skipped because DWM still had it cloaked (Win11 show/minimise
    /// animation). Its cloaked flag clears without a shell event, so callers should rescan soon.
    pub saw_cloaked: bool,
    pub active_hwnd: isize,
    pub active_exe_path: String,
    pub active_class: String,
    pub active_app_name: String,
    pub active_window_title: String,
    pub fullscreen_active: bool,
    pub primary_has_maximized: bool,
    pub foreground_overlaps_menubar: bool,
    pub dock_overlapped: bool,
}

pub fn get_primary_monitor_rects() -> (ScreenRect, ScreenRect) {
    monitor_rects_at(0, 0)
}

/// Both rectangles use physical virtual-desktop coordinates, including negative origins.
pub fn monitor_rects_at(x: i32, y: i32) -> (ScreenRect, ScreenRect) {
    unsafe {
        let hmon = MonitorFromPoint(POINT { x, y }, MONITOR_DEFAULTTONEAREST);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            let mon = ScreenRect {
                left: mi.rcMonitor.left,
                top: mi.rcMonitor.top,
                right: mi.rcMonitor.right,
                bottom: mi.rcMonitor.bottom,
            };
            let work = ScreenRect {
                left: mi.rcWork.left,
                top: mi.rcWork.top,
                right: mi.rcWork.right,
                bottom: mi.rcWork.bottom,
            };
            return (mon, work);
        }
    }
    let fallback = ScreenRect {
        left: 0,
        top: 0,
        right: 1920,
        bottom: 1080,
    };
    (fallback, fallback)
}

/// Physical monitor rectangles paired with their Windows display-source names (`\\.\DISPLAY1`, ...).
/// The device name stays stable across resolution/arrangement changes on the same output and is
/// used as the identity for custom Stage Wall chain-launch rules.
pub fn monitor_device_names() -> Vec<(ScreenRect, String)> {
    unsafe extern "system" fn collect(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let monitors = unsafe { &mut *(data.0 as *mut Vec<(ScreenRect, String)>) };
        let mut mi = MONITORINFOEXW::default();
        mi.monitorInfo.cbSize = std::mem::size_of::<MONITORINFOEXW>() as u32;
        if unsafe { GetMonitorInfoW(hmon, &mut mi.monitorInfo) }.as_bool() {
            monitors.push((
                ScreenRect {
                    left: mi.monitorInfo.rcMonitor.left,
                    top: mi.monitorInfo.rcMonitor.top,
                    right: mi.monitorInfo.rcMonitor.right,
                    bottom: mi.monitorInfo.rcMonitor.bottom,
                },
                from_wide_slice(&mi.szDevice),
            ));
        }
        BOOL(1)
    }

    let mut monitors = Vec::<(ScreenRect, String)>::new();
    unsafe {
        let _ = EnumDisplayMonitors(
            None,
            None,
            Some(collect),
            LPARAM(&mut monitors as *mut _ as isize),
        );
    }
    monitors
}

#[derive(Debug, Clone, PartialEq)]
pub struct MonitorMode {
    /// Stable Windows display-source name (`\\.\DISPLAY1`, ...), used as the per-display key.
    pub device: String,
    pub rect: ScreenRect,
    pub refresh_hz: u32,
}

/// Current mode for every attached display. Mixed-refresh setups (for example 60 Hz primary
/// + 160 Hz secondary) deliberately keep each display's own value instead of reusing the
/// primary monitor's mode.
pub fn monitor_modes() -> Vec<MonitorMode> {
    monitor_device_names()
        .into_iter()
        .filter_map(|(rect, device)| {
            let wide: Vec<u16> = device.encode_utf16().chain(std::iter::once(0)).collect();
            let mut devmode = DEVMODEW {
                dmSize: std::mem::size_of::<DEVMODEW>() as u16,
                ..Default::default()
            };
            let ok = unsafe {
                EnumDisplaySettingsW(PCWSTR(wide.as_ptr()), ENUM_CURRENT_SETTINGS, &mut devmode)
            };
            (ok.as_bool() && (24..=1000).contains(&devmode.dmDisplayFrequency))
                .then_some(MonitorMode {
                    device,
                    rect,
                    refresh_hz: devmode.dmDisplayFrequency,
                })
        })
        .collect()
}

pub fn secondary_monitor_rects(taskbars_hidden: bool, include_lift: bool) -> Vec<(ScreenRect, i32)> {
    unsafe extern "system" fn collect(
        hmon: HMONITOR,
        _hdc: HDC,
        _rect: *mut RECT,
        data: LPARAM,
    ) -> BOOL {
        let monitors = unsafe { &mut *(data.0 as *mut Vec<(ScreenRect, i32)>) };
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if unsafe { GetMonitorInfoW(hmon, &mut mi) }.as_bool() && mi.dwFlags & 1 == 0 {
            monitors.push((ScreenRect {
                left: mi.rcMonitor.left,
                top: mi.rcMonitor.top,
                right: mi.rcMonitor.right,
                bottom: mi.rcMonitor.bottom,
            }, 0));
        }
        BOOL(1)
    }

    let mut monitors = Vec::<(ScreenRect, i32)>::new();
    unsafe {
        let _ = EnumDisplayMonitors(None, None, Some(collect), LPARAM(&mut monitors as *mut _ as isize));
    }
    if include_lift && !monitors.is_empty() && !taskbars_hidden && !get_taskbar_auto_hide() {
        for hwnd in secondary_taskbar_windows() {
            let mut rect = RECT::default();
            if unsafe { !IsWindowVisible(hwnd).as_bool() || GetWindowRect(hwnd, &mut rect).is_err() }
                || window_region_is_empty(hwnd)
            {
                continue;
            }
            let center_x = rect.left + (rect.right - rect.left) / 2;
            for (monitor, lift) in &mut monitors {
                if center_x >= monitor.left && center_x < monitor.right
                    && rect.top >= monitor.top && rect.top < monitor.bottom
                {
                    *lift = compute_bottom_taskbar_lift_px(
                        monitor.height(), rect.top - monitor.top, rect.bottom - monitor.top, true, false,
                    );
                }
            }
        }
    }
    monitors.sort_by_key(|(rect, _)| (rect.left, rect.top));
    monitors
}

pub fn monitor_dpi_scale(monitor: ScreenRect) -> Option<f32> {
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, MDT_EFFECTIVE_DPI};

    let point = POINT {
        x: monitor.left + monitor.width() / 2,
        y: monitor.top + monitor.height() / 2,
    };
    let mut dpi_x = 0;
    let mut dpi_y = 0;
    let handle = unsafe { MonitorFromPoint(point, MONITOR_DEFAULTTOPRIMARY) };
    unsafe { GetDpiForMonitor(handle, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.ok()?;
    (dpi_x > 0).then_some(dpi_x as f32 / 96.0)
}

pub(crate) fn monitor_handle(rect: ScreenRect) -> Option<HMONITOR> {
    let center = POINT {
        x: rect.left + rect.width() / 2,
        y: rect.top + rect.height() / 2,
    };
    let handle = unsafe { MonitorFromPoint(center, MONITOR_DEFAULTTONEAREST) };
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    if unsafe { GetMonitorInfoW(handle, &mut info) }.as_bool()
        && (info.rcMonitor.left, info.rcMonitor.top, info.rcMonitor.right, info.rcMonitor.bottom)
            == (rect.left, rect.top, rect.right, rect.bottom)
    {
        Some(handle)
    } else {
        None
    }
}

pub fn window_is_on_monitor(hwnd_id: isize, rect: ScreenRect) -> bool {
    let Some(monitor) = monitor_handle(rect) else { return false };
    let hwnd = hwnd_from_isize(hwnd_id);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
        // MonitorFromWindow returns the *nearest* monitor even for a window parked far
        // off-screen, which made Dock clicks believe a lost window was already "here".
        // Check the real window rectangle against the target monitor instead; minimized
        // windows use their saved restore placement because their live rect is -32000.
        let window_rect = if IsIconic(hwnd).as_bool() {
            window_restore_rect(hwnd_id)
        } else {
            let mut r = RECT::default();
            GetWindowRect(hwnd, &mut r).is_ok().then_some(ScreenRect {
                left: r.left,
                top: r.top,
                right: r.right,
                bottom: r.bottom,
            })
        };
        let Some(wr) = window_rect else { return false };
        let mut target = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(monitor, &mut target).as_bool() {
            return false;
        }
        let mr = target.rcMonitor;
        wr.right > mr.left && wr.left < mr.right && wr.bottom > mr.top && wr.top < mr.bottom
    }
}

/// True when the window's live rectangle (or saved restore placement when minimized)
/// intersects no physical display at all. Used to recover windows parked far off-screen.
pub fn window_is_entirely_offscreen(hwnd_id: isize) -> bool {
    let hwnd = hwnd_from_isize(hwnd_id);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
        let rect = if IsIconic(hwnd).as_bool() {
            let mut placement = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            GetWindowPlacement(hwnd, &mut placement)
                .is_ok()
                .then_some(placement.rcNormalPosition)
        } else {
            let mut r = RECT::default();
            GetWindowRect(hwnd, &mut r).is_ok().then_some(r)
        };
        let Some(r) = rect else { return false };
        MonitorFromRect(&r, MONITOR_DEFAULTTONULL).is_invalid()
    }
}

/// Tiny helper windows and the -32000 parking coordinates of withdrawn/minimized
/// windows are omitted from snapshots. A normal-sized titled window that merely
/// lost its position (e.g. Chrome at -21333) must be kept so Dock can recover it.
fn window_rect_is_ignorable_helper(rect: ScreenRect, minimized: bool) -> bool {
    !minimized
        && (rect.width() < 48
            || rect.height() < 48
            || rect.right <= -30000
            || rect.bottom <= -30000
            || rect.left >= 30000
            || rect.top >= 30000)
}

/// Saved restore position of a minimized window. Its live `GetWindowRect` is parked far
/// off-screen, so Stage Wall uses this placement to decide which physical monitor owns it.
pub fn window_restore_rect(hwnd_id: isize) -> Option<ScreenRect> {
    let hwnd = hwnd_from_isize(hwnd_id);
    unsafe {
        let mut placement = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(hwnd, &mut placement).is_err() {
            return None;
        }
        let rect = ScreenRect {
            left: placement.rcNormalPosition.left,
            top: placement.rcNormalPosition.top,
            right: placement.rcNormalPosition.right,
            bottom: placement.rcNormalPosition.bottom,
        };
        (rect.width() > 0 && rect.height() > 0).then_some(rect)
    }
}

/// Computes the target rectangle (and maximised state) for transferring a window into `rect`'s monitor.
fn monitor_transfer_rect(hwnd: HWND, rect: ScreenRect) -> Option<(i32, i32, i32, i32, bool)> {
    let target = monitor_handle(rect)?;
    unsafe {
        let source = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        let mut from = MONITORINFO { cbSize: std::mem::size_of::<MONITORINFO>() as u32, ..Default::default() };
        let mut to = from;
        let mut placement = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if !GetMonitorInfoW(source, &mut from).as_bool()
            || !GetMonitorInfoW(target, &mut to).as_bool()
            || GetWindowPlacement(hwnd, &mut placement).is_err()
        {
            return None;
        }
        // A window whose saved normal rectangle intersects no display was parked/lost
        // off-screen (e.g. Chrome at -21333). The ordinary "relative to source monitor"
        // math would clamp to the target origin and keep its unusable tiny size, so
        // rebuild a comfortable rectangle centered in the target work area instead.
        let normal = placement.rcNormalPosition;
        let normal_on_any_display =
            !MonitorFromRect(&normal, MONITOR_DEFAULTTONULL).is_invalid();
        if !normal_on_any_display {
            let work = to.rcWork;
            let work_w = (work.right - work.left).max(1);
            let work_h = (work.bottom - work.top).max(1);
            let width = work_w.min(1100).max(320);
            let height = work_h.min(760).max(240);
            let left = work.left + (work_w - width) / 2;
            let top = work.top + (work_h - height) / 2;
            return Some((left, top, width, height, false));
        }
        // WINDOWPLACEMENT uses workspace coordinates for ordinary application windows.
        let tool_window = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0;
        let src_origin = if tool_window { from.rcWork } else { from.rcMonitor };
        let dst_origin = if tool_window { to.rcWork } else { to.rcMonitor };
        let width = (normal.right - normal.left).clamp(1, (to.rcWork.right - to.rcWork.left).max(1));
        let height = (normal.bottom - normal.top).clamp(1, (to.rcWork.bottom - to.rcWork.top).max(1));
        let left = dst_origin.left
            + (normal.left - src_origin.left).clamp(0, (to.rcWork.right - to.rcWork.left - width).max(0));
        let top = dst_origin.top
            + (normal.top - src_origin.top).clamp(0, (to.rcWork.bottom - to.rcWork.top - height).max(0));
        let maximized = placement.showCmd == SW_SHOWMAXIMIZED.0 as u32 || IsZoomed(hwnd).as_bool();
        Some((left, top, width, height, maximized))
    }
}

/// Transfer the normal placement between work areas while keeping the current show state.
pub fn move_window_to_monitor(hwnd_id: isize, rect: ScreenRect) -> bool {
    let Some(target) = monitor_handle(rect) else { return false };
    let hwnd = hwnd_from_isize(hwnd_id);
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || is_cloaked(hwnd) || IsHungAppWindow(hwnd).as_bool() {
            return false;
        }
        let source = MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST);
        // MonitorFromWindow returns the nearest display even when the window is parked
        // entirely outside the virtual desktop, so only skip the move when its real
        // rectangle actually intersects the target display.
        if source == target && window_is_on_monitor(hwnd_id, rect) {
            return true;
        }
        let Some((left, top, width, height, _)) = monitor_transfer_rect(hwnd, rect) else {
            return false;
        };
        let mut placement = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(hwnd, &mut placement).is_err() {
            return false;
        }
        placement.rcNormalPosition = RECT { left, top, right: left + width, bottom: top + height };
        // WPF_ASYNCWINDOWPLACEMENT avoids blocking the shell if the target owns another queue.
        placement.flags |= windows::Win32::UI::WindowsAndMessaging::WPF_ASYNCWINDOWPLACEMENT;
        IsWindowVisible(hwnd).as_bool() && SetWindowPlacement(hwnd, &placement).is_ok()
    }
}

/// Makes a minimized/hidden window visible before an explicit Stage Wall transfer.
/// The target cockpit only adopts visible windows, and a minimized window's off-screen
/// `GetWindowRect` cannot supply a trustworthy monitor centre.
pub fn reveal_window_for_transfer(hwnd_id: isize) -> bool {
    let hwnd = hwnd_from_isize(hwnd_id);
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || is_cloaked(hwnd) {
            return false;
        }
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            // ShowWindow 会同步等目标线程处理 WM_SHOWWINDOW；目标挂起时会把主循环冻住几秒。
            // 这里只需要"让它开始恢复"，用异步版本即可。
            let _ = ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE);
            if IsIconic(hwnd).as_bool() {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            }
        }
        IsWindowVisible(hwnd).as_bool()
    }
}

/// Synchronous last resort for frames that ignore `WINDOWPLACEMENT` (UWP `ApplicationFrameWindow`,
/// XAML islands): moves the window rectangle directly and re-maximises it where it used to be.
pub fn force_move_window_to_monitor(hwnd_id: isize, rect: ScreenRect) -> bool {
    let hwnd = hwnd_from_isize(hwnd_id);
    unsafe {
        if !IsWindowVisible(hwnd).as_bool() || is_cloaked(hwnd) {
            return false;
        }
        let Some((left, top, width, height, maximized)) = monitor_transfer_rect(hwnd, rect) else {
            return false;
        };
        let moved = SetWindowPos(
            hwnd,
            None,
            left,
            top,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        )
        .is_ok();
        if moved && maximized && IsWindowVisible(hwnd).as_bool() && !IsZoomed(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_MAXIMIZE);
        }
        moved
    }
}

/// Apps that restore their own remembered placement right after activation (Chromium, Electron,
/// Office, UWP frames) can undo a cross-monitor move. Re-assert the target monitor a few times in a
/// short bounded background pass; verification falls back to an explicit rectangle move.
pub fn schedule_monitor_correction(hwnd_id: isize, rect: ScreenRect) {
    correct_monitor_for_process(hwnd_id, window_process_id(hwnd_id), rect);
}

fn correct_monitor_for_process(hwnd_id: isize, pid: u32, rect: ScreenRect) {
    if !is_live_app_window(hwnd_id, pid) {
        return;
    }
    std::thread::spawn(move || {
        for (index, delay) in [90_u64, 260, 520].into_iter().enumerate() {
            std::thread::sleep(std::time::Duration::from_millis(delay));
            if !is_live_app_window(hwnd_id, pid) {
                return;
            }
            if window_is_on_monitor(hwnd_id, rect) {
                continue;
            }
            move_window_to_monitor(hwnd_id, rect);
            if index == 2
                && is_live_app_window(hwnd_id, pid)
                && !window_is_on_monitor(hwnd_id, rect)
            {
                force_move_window_to_monitor(hwnd_id, rect);
            }
        }
    });
}

pub fn window_monitor_work_area(hwnd_id: isize) -> ScreenRect {
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    unsafe {
        let monitor = MonitorFromWindow(hwnd_from_isize(hwnd_id), MONITOR_DEFAULTTONEAREST);
        if GetMonitorInfoW(monitor, &mut info).as_bool() {
            let rect = info.rcWork;
            return ScreenRect { left: rect.left, top: rect.top, right: rect.right, bottom: rect.bottom };
        }
    }
    get_primary_monitor_rects().1
}

static PID_EXE_CACHE: OnceLock<Mutex<HashMap<u32, (u64, String)>>> = OnceLock::new();

/// App identity a window declares through the Windows `AppUserModel` shell properties.
/// These are the same properties Explorer uses to group windows with pinned apps.
#[derive(Debug, Clone, Default)]
pub struct WindowAppIdentity {
    pub app_user_model_id: String,
    pub relaunch_exe: String,
    pub relaunch_display_name: String,
}

pub(crate) fn prop_store_string(store: &IPropertyStore, key: &PROPERTYKEY) -> String {
    unsafe {
        let Ok(mut value) = store.GetValue(key) else {
            return String::new();
        };
        let result = match PropVariantToStringAlloc(&value) {
            Ok(text) => {
                let s = text.to_string().unwrap_or_default();
                CoTaskMemFree(Some(text.0.cast()));
                s
            }
            Err(_) => String::new(),
        };
        let _ = PropVariantClear(&mut value);
        result
    }
}

/// Extracts the executable path from a Windows `RelaunchCommand`.
/// Handles quoted commands with arguments, unquoted commands that end at `.exe`
/// (Steam declares `C:\Program Files (x86)\Steam\steam.exe` with spaces and no quotes),
/// and `%ENV%` references.
pub fn relaunch_command_exe(command: &str) -> String {
    let command = command.trim();
    if command.is_empty() {
        return String::new();
    }
    let raw = if let Some(rest) = command.strip_prefix('"') {
        match rest.find('"') {
            Some(end) => rest[..end].trim(),
            None => return String::new(),
        }
    } else {
        let lower = command.to_ascii_lowercase();
        if let Some(pos) = lower.find(".exe") {
            let end = pos + 4;
            let boundary = command[end..]
                .chars()
                .next()
                .is_none_or(|c| c.is_whitespace());
            if boundary {
                command[..end].trim()
            } else {
                command.split_whitespace().next().unwrap_or("").trim()
            }
        } else {
            command.split_whitespace().next().unwrap_or("").trim()
        }
    };
    crate::icons::expand_env_vars(raw)
}

/// Reads `AppUserModel.ID`, `RelaunchCommand` and its display name from a top-level window.
pub fn window_app_identity(hwnd_id: isize) -> WindowAppIdentity {
    let hwnd = hwnd_from_isize(hwnd_id);
    if hwnd.0.is_null() {
        return WindowAppIdentity::default();
    }
    unsafe {
        let initialized = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let identity = (|| {
            let store: IPropertyStore = SHGetPropertyStoreForWindow(hwnd).ok()?;
            let app_user_model_id =
                prop_store_string(&store, &crate::launch::APP_USER_MODEL_ID);
            let command =
                prop_store_string(&store, &crate::launch::APP_USER_MODEL_RELAUNCH_COMMAND);
            let relaunch_display_name = prop_store_string(
                &store,
                &crate::launch::APP_USER_MODEL_RELAUNCH_DISPLAY_NAME,
            );
            Some(WindowAppIdentity {
                app_user_model_id,
                relaunch_exe: relaunch_command_exe(&command),
                relaunch_display_name,
            })
        })()
        .unwrap_or_default();
        if initialized {
            CoUninitialize();
        }
        identity
    }
}

pub(crate) fn packaged_frame_app_id(frame: HWND) -> Option<String> {
    // The shell property survives minimization, when the CoreWindow can detach from its frame.
    unsafe {
        let initialized = CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok();
        let id = (|| {
            let store: IPropertyStore = SHGetPropertyStoreForWindow(frame).ok()?;
            let mut value = store.GetValue(&crate::launch::APP_USER_MODEL_ID).ok()?;
            let text = PropVariantToStringAlloc(&value);
            let _ = PropVariantClear(&mut value);
            let text = text.ok()?;
            let id = text.to_string().ok();
            CoTaskMemFree(Some(text.0.cast()));
            id.filter(|id| crate::launch::is_packaged_app_id(id))
        })();
        if initialized {
            CoUninitialize();
        }
        if id.is_some() {
            return id;
        }
    }

    unsafe extern "system" fn find_core(hwnd: HWND, data: LPARAM) -> BOOL {
        if get_window_class(hwnd) != "Windows.UI.Core.CoreWindow" {
            return BOOL(1);
        }
        unsafe {
            let mut pid = 0;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if let Ok(process) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) {
                let mut buf = [0u16; 256];
                let mut len = buf.len() as u32;
                let status = GetApplicationUserModelId(process, &mut len, Some(PWSTR(buf.as_mut_ptr())));
                let _ = CloseHandle(process);
                if status == ERROR_SUCCESS {
                    let result = &mut *(data.0 as *mut Option<String>);
                    *result = Some(from_wide_slice(&buf));
                    return BOOL(0);
                }
            }
        }
        BOOL(1)
    }
    let mut id: Option<String> = None;
    unsafe { let _ = EnumChildWindows(Some(frame), Some(find_core), LPARAM(&mut id as *mut _ as isize)); }
    id
}

fn packaged_frame_has_content(frame: HWND) -> bool {
    unsafe extern "system" fn find_core(hwnd: HWND, data: LPARAM) -> BOOL {
        if get_window_class(hwnd) == "Windows.UI.Core.CoreWindow" {
            unsafe { *(data.0 as *mut bool) = true };
            return BOOL(0);
        }
        BOOL(1)
    }
    let mut found = false;
    unsafe { let _ = EnumChildWindows(Some(frame), Some(find_core), LPARAM(&mut found as *mut _ as isize)); }
    found
}

fn query_exe_path(pid: u32) -> String {
    let cache = PID_EXE_CACHE.get_or_init(|| Mutex::new(HashMap::with_capacity(64)));
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut creation = FILETIME::default();
        let mut exit_ft = FILETIME::default();
        let mut kernel_ft = FILETIME::default();
        let mut user_ft = FILETIME::default();
        let creation_key =
            if GetProcessTimes(h, &mut creation, &mut exit_ft, &mut kernel_ft, &mut user_ft).is_ok()
            {
                let k = ((creation.dwHighDateTime as u64) << 32) | (creation.dwLowDateTime as u64);
                if k != 0 {
                    if let Some((cached_k, hit)) = cache.lock().get(&pid) {
                        if *cached_k == k {
                            let out = hit.clone();
                            let _ = CloseHandle(h);
                            return out;
                        }
                    }
                }
                k
            } else {
                0
            };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(
            h,
            PROCESS_NAME_WIN32,
            PWSTR(buf.as_mut_ptr()),
            &mut len,
        )
        .is_ok();
        let _ = CloseHandle(h);
        if !ok {
            return String::new();
        }
        let resolved = String::from_utf16_lossy(&buf[..len as usize]);
        if !resolved.is_empty() && creation_key != 0 {
            let mut map = cache.lock();
            if map.len() > 256 {
                map.clear();
            }
            map.insert(pid, (creation_key, resolved.clone()));
        }
        resolved
    }
}

static DESKTOP_WIN_EVENT_HANDLE: AtomicIsize = AtomicIsize::new(0);
static WIN_HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static STAGE_CONFINEMENT_ACTIVE: AtomicBool = AtomicBool::new(false);
// The hook only records the window. Process lookup runs on the event hub.
static FLASH_WINDOW: AtomicIsize = AtomicIsize::new(0);
const HSHELL_FLASH: u32 = HSHELL_REDRAW | 0x8000;

pub fn is_wechat_process(pid: u32) -> bool {
    pid != 0 && tray_chat_group_for_exe_path(&query_exe_path(pid)) == Some("wechat")
}

pub fn take_wechat_flash() -> Option<u32> {
    let hwnd = FLASH_WINDOW.swap(0, Ordering::AcqRel);
    if hwnd == 0 { return None; }
    let pid = window_process_id(hwnd);
    (pid != 0 && !is_process_foreground(pid)
        && is_wechat_process(pid)
        && window_belongs_to_process(hwnd, pid)).then_some(pid)
}

static SHELLHOOK_MSG_ID: AtomicU32 = AtomicU32::new(0);
const WM_APP_SYNC_STAGE_HOOKS: u32 = WM_USER + 0x55;
const HSHELL_RUDEAPPACTIVATED: u32 = 0x8004; // HSHELL_WINDOWACTIVATED | HSHELL_HIGHBIT

fn notify_stage_hook_thread() {
    let tid = WIN_HOOK_THREAD_ID.load(Ordering::Acquire);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_APP_SYNC_STAGE_HOOKS, WPARAM(0), LPARAM(0));
        }
    }
}

/// Ultra-lightweight (`~2us`) geometry signature of the single current foreground window so the
/// 1Hz hub loop detects F11 fullscreen video / maximize transitions WITHOUT installing a global
/// `EVENT_OBJECT_LOCATIONCHANGE` hook (which floods `win32kfull.sys` at 1000Hz on every mouse move!).
pub fn foreground_window_geom_sig() -> (isize, i32, i32, i32, i32, bool, u32) {
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return (0, 0, 0, 0, 0, false, 0);
        }
        let mut rc = RECT::default();
        let _ = GetWindowRect(fg, &mut rc);
        (
            hwnd_to_isize(fg),
            rc.left,
            rc.top,
            rc.right,
            rc.bottom,
            IsZoomed(fg).as_bool(),
            GetWindowLongPtrW(fg, GWL_STYLE) as u32,
        )
    }
}

struct StageConfinementState {
    /// Mounted HWND -> allowed physical visible slot (`ScreenRect`) inside Stage Wall's golden frame
    slots: HashMap<isize, ScreenRect>,
    /// Per-cockpit owner maps (primary=0, each secondary monitor has its own stable owner id) so
    /// multiple Stage Walls can coexist without one screen's restore clearing another's slots.
    owners: HashMap<usize, HashMap<isize, ScreenRect>>,
    /// HWNDs currently inside an interactive Win32 mouse drag/resize (`MOVESIZESTART..MOVESIZEEND`)
    in_movesize: HashSet<isize>,
    /// Anti-oscillation cache `(last_observed_vis, slot)` so apps with `ptMinTrackSize > slot` never loop
    last_enforced: HashMap<isize, (ScreenRect, ScreenRect)>,
}

fn stage_confinement() -> &'static Mutex<StageConfinementState> {
    static STATE: OnceLock<Mutex<StageConfinementState>> = OnceLock::new();
    STATE.get_or_init(|| {
        Mutex::new(StageConfinementState {
            slots: HashMap::new(),
            owners: HashMap::new(),
            in_movesize: HashSet::new(),
            last_enforced: HashMap::new(),
        })
    })
}

/// Pure geometry helper: keeps a window's visible rectangle strictly inside its golden Stage Wall
/// slot. Windows already smaller & inside `slot` keep their exact position/size (so users can
/// freely move/resize inside the box); oversized or out-of-bounds edges clamp flush to `slot`!
pub fn clamp_rect_inside_slot(vis: ScreenRect, slot: ScreenRect) -> ScreenRect {
    let slot_w = slot.width().max(160);
    let slot_h = slot.height().max(120);
    let cw = vis.width().clamp(160.min(slot_w), slot_w);
    let ch = vis.height().clamp(120.min(slot_h), slot_h);
    let max_left = (slot.right - cw).max(slot.left);
    let max_top = (slot.bottom - ch).max(slot.top);
    let cx = vis.left.clamp(slot.left, max_left);
    let cy = vis.top.clamp(slot.top, max_top);
    ScreenRect {
        left: cx,
        top: cy,
        right: cx + cw,
        bottom: cy + ch,
    }
}

/// Returns true if `vis` escapes outside `slot` by more than `tol` physical pixels on any edge.
pub fn rect_escapes_slot(vis: ScreenRect, slot: ScreenRect, tol: i32) -> bool {
    vis.left < slot.left - tol
        || vis.top < slot.top - tol
        || vis.right > slot.right + tol
        || vis.bottom > slot.bottom + tol
}

/// True while the user is holding a Stage-mounted real window in the native move/resize loop.
/// Cockpits must not re-mount, restore, clamp or adopt the window during that user gesture.
pub fn stage_window_in_user_movesize(hwnd_id: isize) -> bool {
    stage_confinement().lock().in_movesize.contains(&hwnd_id)
}

/// True while some cockpit still has this window confined to one of its Stage slots.
pub fn stage_window_has_confined_slot(hwnd_id: isize) -> bool {
    stage_confinement().lock().slots.contains_key(&hwnd_id)
}

fn remove_stage_slot_from_state(st: &mut StageConfinementState, hwnd_id: isize) {
    for owner_slots in st.owners.values_mut() {
        owner_slots.remove(&hwnd_id);
    }
    st.owners.retain(|_, owner_slots| !owner_slots.is_empty());
    st.last_enforced.remove(&hwnd_id);
    rebuild_stage_confined_slots(st);
}

/// A slot always sits inside its owning cockpit's monitor. Comparing the live window's monitor
/// with the slot's monitor distinguishes "user moved inside the slot" (clamp) from "user dragged
/// the window to another display" (release ownership instead of snapping it back).
fn window_is_on_slot_monitor(hwnd: HWND, slot: ScreenRect) -> bool {
    unsafe {
        let slot_center = POINT {
            x: slot.left + slot.width() / 2,
            y: slot.top + slot.height() / 2,
        };
        MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST)
            == MonitorFromPoint(slot_center, MONITOR_DEFAULTTONEAREST)
    }
}

fn rebuild_stage_confined_slots(st: &mut StageConfinementState) {
    st.slots.clear();
    for owner_slots in st.owners.values() {
        st.slots.extend(owner_slots.iter().map(|(&h, &r)| (h, r)));
    }
    st.last_enforced
        .retain(|h, (_, prev_slot)| st.slots.get(h) == Some(prev_slot));
    STAGE_CONFINEMENT_ACTIVE.store(!st.slots.is_empty(), Ordering::Release);
}

/// Updates one Stage Wall owner's real-window confinement map (`mounted_hwnd -> physical slot`)
/// and notifies `macdesk-win-hook` to attach/detach per-PID `EVENT_OBJECT_LOCATIONCHANGE` hooks!
pub fn set_stage_confined_slots(owner: usize, mounted: &HashMap<isize, ScreenRect>) {
    let mut st = stage_confinement().lock();
    if mounted.is_empty() {
        st.owners.remove(&owner);
    } else {
        st.owners.insert(owner, mounted.clone());
    }
    rebuild_stage_confined_slots(&mut st);
    drop(st);
    notify_stage_hook_thread();
}

/// Removes a single HWND from confinement BEFORE restoring its desktop `WINDOWPLACEMENT`.
pub fn remove_stage_confined_slot(owner: usize, hwnd_id: isize) {
    let mut st = stage_confinement().lock();
    if let Some(owner_slots) = st.owners.get_mut(&owner) {
        owner_slots.remove(&hwnd_id);
        if owner_slots.is_empty() {
            st.owners.remove(&owner);
        }
    }
    st.last_enforced.remove(&hwnd_id);
    rebuild_stage_confined_slots(&mut st);
    drop(st);
    notify_stage_hook_thread();
}

/// Clears one Stage Wall owner's confinement slots BEFORE restoring windows on cockpit exit/drop.
pub fn clear_stage_confined_slots(owner: usize) {
    let mut st = stage_confinement().lock();
    st.owners.remove(&owner);
    rebuild_stage_confined_slots(&mut st);
    drop(st);
    notify_stage_hook_thread();
}

unsafe fn query_visible_window_rect(hwnd: HWND) -> Option<ScreenRect> {
    unsafe {
        let mut frame = RECT::default();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut frame as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_ok()
            && frame.right > frame.left
            && frame.bottom > frame.top
        {
            return Some(ScreenRect {
                left: frame.left,
                top: frame.top,
                right: frame.right,
                bottom: frame.bottom,
            });
        }
        let mut wr = RECT::default();
        if GetWindowRect(hwnd, &mut wr).is_ok() && wr.right > wr.left && wr.bottom > wr.top {
            return Some(ScreenRect {
                left: wr.left,
                top: wr.top,
                right: wr.right,
                bottom: wr.bottom,
            });
        }
        None
    }
}

/// Enforces that a Stage Wall mounted real window stays strictly inside its golden card `slot`:
/// - Clicking Maximize (`□`) or double-clicking titlebar un-maximizes and fills `slot` flush!
/// - Dragging/resizing outside `slot` clamps cleanly back inside `slot` without fighting in-slot movement!
fn confine_real_window_to_slot(hwnd_id: isize, slot: ScreenRect) {
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool()
        {
            return;
        }
        let zoomed = IsZoomed(hwnd).as_bool();
        if zoomed {
            let _ = ShowWindowAsync(hwnd, SW_SHOWNOACTIVATE);
            if IsZoomed(hwnd).as_bool() {
                let _ = ShowWindowAsync(hwnd, SW_RESTORE);
            }
            let (pl, pt, pr, pb) = dwm_invisible_border_insets(hwnd);
            let x = slot.left - pl;
            let y = slot.top - pt;
            let w = (slot.width() + pl + pr).max(160);
            let h = (slot.height() + pt + pb).max(120);
            let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
            if let Some(after) = query_visible_window_rect(hwnd) {
                stage_confinement()
                    .lock()
                    .last_enforced
                    .insert(hwnd_id, (after, slot));
            }
            return;
        }

        let Some(vis) = query_visible_window_rect(hwnd) else {
            return;
        };
        if !rect_escapes_slot(vis, slot, 2) {
            stage_confinement().lock().last_enforced.remove(&hwnd_id);
            return;
        }
        {
            let st = stage_confinement().lock();
            if st.last_enforced.get(&hwnd_id) == Some(&(vis, slot)) {
                return;
            }
        }

        let clamped = clamp_rect_inside_slot(vis, slot);
        let (pl, pt, pr, pb) = dwm_invisible_border_insets(hwnd);
        let x = clamped.left - pl;
        let y = clamped.top - pt;
        let w = (clamped.width() + pl + pr).max(160);
        let h = (clamped.height() + pt + pb).max(120);
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
        if let Some(after) = query_visible_window_rect(hwnd) {
            stage_confinement()
                .lock()
                .last_enforced
                .insert(hwnd_id, (after, slot));
        }
    }
}

unsafe extern "system" fn desktop_winevent_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    id_object: i32,
    id_child: i32,
    _thread: u32,
    _time: u32,
) {
    if id_object != 0 || id_child != 0 || hwnd.0.is_null() {
        return;
    }
    let hid = hwnd_to_isize(hwnd);
    // Track every native move/resize even before any Stage slot exists: an unmounted
    // window dragged from another display must not be adopted by a cockpit mid-drag.
    if event == EVENT_SYSTEM_MOVESIZESTART {
        stage_confinement().lock().in_movesize.insert(hid);
    } else if event == EVENT_SYSTEM_MOVESIZEEND {
        // Always clear the gesture flag, even if its slot was already released mid-drag.
        stage_confinement().lock().in_movesize.remove(&hid);
    }
    // Instant zero-polling confinement for Stage Wall mounted real windows:
    // - Clicking Maximize (□) fills the golden card slot instead of overflowing full-screen!
    // - Dragging/resizing outside the golden card snaps cleanly back inside on release (zero drag jitter)!
    if STAGE_CONFINEMENT_ACTIVE.load(Ordering::Acquire) {
        match event {
            EVENT_SYSTEM_MOVESIZESTART => {
                let mut st = stage_confinement().lock();
                if st.slots.contains_key(&hid) {
                    st.last_enforced.remove(&hid);
                }
                return;
            }
            EVENT_SYSTEM_MOVESIZEEND => {
                let slot = {
                    let mut st = stage_confinement().lock();
                    st.last_enforced.remove(&hid);
                    st.slots.get(&hid).copied()
                };
                if let Some(s) = slot {
                    if window_is_on_slot_monitor(hwnd, s) {
                        confine_real_window_to_slot(hid, s);
                    } else {
                        // The user dropped a Stage-mounted window on another display. Never
                        // snap it back: forget the source slot so a later location change or
                        // owner reconciliation cannot clamp it to the old monitor.
                        let mut st = stage_confinement().lock();
                        remove_stage_slot_from_state(&mut st, hid);
                    }
                    // Fall through: the worker must still receive MOVESIZEEND so it rescans
                    // and wakes Stage walls (source releases ownership, destination may adopt).
                }
            }
            EVENT_OBJECT_LOCATIONCHANGE => {
                let (slot, dragging) = {
                    let st = stage_confinement().lock();
                    (st.slots.get(&hid).copied(), st.in_movesize.contains(&hid))
                };
                if let Some(s) = slot {
                    let zoomed = unsafe { IsZoomed(hwnd).as_bool() };
                    if zoomed {
                        stage_confinement().lock().in_movesize.remove(&hid);
                        confine_real_window_to_slot(hid, s);
                    } else if !dragging {
                        confine_real_window_to_slot(hid, s);
                    }
                    // Suppress redundant full desktop window rescans for in-cockpit window moves!
                    return;
                }
            }
            _ => {}
        }
    }
    if event == EVENT_SYSTEM_MOVESIZESTART || event == EVENT_OBJECT_LOCATIONCHANGE {
        return;
    }
    if !matches!(
        event,
        EVENT_SYSTEM_FOREGROUND
            | EVENT_SYSTEM_MOVESIZEEND
            | EVENT_SYSTEM_MINIMIZESTART
            | EVENT_SYSTEM_MINIMIZEEND
    ) {
        return;
    }
    desktop_window_event_queue()
        .lock()
        .push_back((event, hwnd_to_isize(hwnd)));
    let raw = DESKTOP_WIN_EVENT_HANDLE.load(Ordering::Relaxed);
    if raw != 0 {
        unsafe {
            let _ = SetEvent(HANDLE(raw as *mut _));
        }
    }
}

fn desktop_window_event_queue() -> &'static Mutex<VecDeque<(u32, isize)>> {
    static QUEUE: OnceLock<Mutex<VecDeque<(u32, isize)>>> = OnceLock::new();
    QUEUE.get_or_init(|| Mutex::new(VecDeque::with_capacity(16)))
}

/// Drains the lightweight foreground/minimize/move-end notifications recorded by the
/// desktop WinEvent hook, so the event hub can snapshot window frames at the right time.
pub fn take_desktop_window_events() -> Vec<(u32, isize)> {
    let mut q = desktop_window_event_queue().lock();
    q.drain(..).collect()
}

unsafe extern "system" fn shell_hook_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let sh_msg = SHELLHOOK_MSG_ID.load(Ordering::Relaxed);
    if sh_msg != 0 && msg == sh_msg {
        let code = (wparam.0 & 0xFFFF) as u32;
        if code == HSHELL_FLASH {
            FLASH_WINDOW.store(lparam.0, Ordering::Release);
        }
        if matches!(
            code,
            HSHELL_WINDOWCREATED
                | HSHELL_WINDOWDESTROYED
                | HSHELL_WINDOWACTIVATED
                | HSHELL_RUDEAPPACTIVATED
                | HSHELL_REDRAW
                | HSHELL_FLASH
        ) {
            let raw = DESKTOP_WIN_EVENT_HANDLE.load(Ordering::Relaxed);
            if raw != 0 {
                unsafe {
                    let _ = SetEvent(HANDLE(raw as *mut _));
                }
            }
        }
        return LRESULT(0);
    }
    unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
}

/// Spawns a zero-noise OS window lifecycle listener using native `RegisterShellHookWindow`
/// (top-level windows ONLY — zero child/DOM/cursor/caret `EVENT_OBJECT_*` kernel storms!)
/// + 3 lightweight `EVENT_SYSTEM_*` hooks + dynamic per-PID `EVENT_OBJECT_LOCATIONCHANGE` hooks
/// attached ONLY to active Stage Wall mounted PIDs and immediately unhooked on cockpit exit!
pub fn spawn_desktop_window_event_hook(wake_event: HANDLE) -> Option<std::thread::JoinHandle<()>> {
    DESKTOP_WIN_EVENT_HANDLE.store(wake_event.0 as isize, Ordering::SeqCst);
    std::thread::Builder::new()
        .name("macdesk-win-hook".into())
        .spawn(move || unsafe {
            WIN_HOOK_THREAD_ID.store(GetCurrentThreadId(), Ordering::SeqCst);
            let flags = WINEVENT_OUTOFCONTEXT | WINEVENT_SKIPOWNPROCESS;

            // 1. Native Windows Shell Hook (exact same zero-chatter mechanism Explorer Taskbar uses!)
            let mut shell_hwnd = HWND::default();
            let mut shell_registered = false;
            let sh_name = to_wide("SHELLHOOK");
            let sh_msg = RegisterWindowMessageW(PCWSTR(sh_name.as_ptr()));
            if sh_msg != 0 {
                SHELLHOOK_MSG_ID.store(sh_msg, Ordering::Release);
                let cls_name = to_wide("MacDeskRS_ShellHookSink");
                let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
                let wc = WNDCLASSW {
                    lpfnWndProc: Some(shell_hook_wnd_proc),
                    hInstance: hinst,
                    lpszClassName: PCWSTR(cls_name.as_ptr()),
                    ..Default::default()
                };
                let _ = RegisterClassW(&wc);
                // RegisterShellHookWindow requires a top-level hidden window (NOT HWND_MESSAGE)
                if let Ok(h) = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(cls_name.as_ptr()),
                    PCWSTR::null(),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    None,
                    None,
                    Some(hinst),
                    None,
                ) {
                    shell_hwnd = h;
                    shell_registered = RegisterShellHookWindow(h).as_bool();
                }
            }

            // 2. Only 3 ultra-clean EVENT_SYSTEM_* hooks (NEVER global EVENT_OBJECT_LOCATIONCHANGE
            //    which fires 1000Hz OBJID_CURSOR kernel IPC on every mouse move system-wide!)
            let hooks = [
                SetWinEventHook(
                    EVENT_SYSTEM_FOREGROUND,
                    EVENT_SYSTEM_FOREGROUND,
                    None,
                    Some(desktop_winevent_proc),
                    0,
                    0,
                    flags,
                ),
                SetWinEventHook(
                    EVENT_SYSTEM_MOVESIZESTART,
                    EVENT_SYSTEM_MOVESIZEEND,
                    None,
                    Some(desktop_winevent_proc),
                    0,
                    0,
                    flags,
                ),
                SetWinEventHook(
                    EVENT_SYSTEM_MINIMIZESTART,
                    EVENT_SYSTEM_MINIMIZEEND,
                    None,
                    Some(desktop_winevent_proc),
                    0,
                    0,
                    flags,
                ),
            ];

            // 3. Dynamic per-PID EVENT_OBJECT_LOCATIONCHANGE hooks for Stage Wall mounted apps ONLY!
            let mut stage_pid_hooks: HashMap<u32, HWINEVENTHOOK> = HashMap::new();
            let sync_stage_hooks = |map: &mut HashMap<u32, HWINEVENTHOOK>| {
                let mut desired_pids: HashSet<u32> = HashSet::new();
                if STAGE_CONFINEMENT_ACTIVE.load(Ordering::Acquire) {
                    let st = stage_confinement().lock();
                    for &hid in st.slots.keys() {
                        let h = hwnd_from_isize(hid);
                        if IsWindow(Some(h)).as_bool() {
                            let mut pid = 0u32;
                            GetWindowThreadProcessId(h, Some(&mut pid));
                            if pid != 0 {
                                desired_pids.insert(pid);
                            }
                        }
                    }
                }
                map.retain(|pid, hk| {
                    if !desired_pids.contains(pid) {
                        if !hk.is_invalid() {
                            let _ = UnhookWinEvent(*hk);
                        }
                        false
                    } else {
                        true
                    }
                });
                for pid in desired_pids {
                    map.entry(pid).or_insert_with(|| {
                        SetWinEventHook(
                            EVENT_OBJECT_LOCATIONCHANGE,
                            EVENT_OBJECT_LOCATIONCHANGE,
                            None,
                            Some(desktop_winevent_proc),
                            pid,
                            0,
                            flags,
                        )
                    });
                }
            };

            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                if msg.message == WM_APP_SYNC_STAGE_HOOKS {
                    sync_stage_hooks(&mut stage_pid_hooks);
                    continue;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            for (_, hk) in stage_pid_hooks.drain() {
                if !hk.is_invalid() {
                    let _ = UnhookWinEvent(hk);
                }
            }
            for h in hooks {
                if !h.is_invalid() {
                    let _ = UnhookWinEvent(h);
                }
            }
            if shell_registered && !shell_hwnd.0.is_null() {
                let _ = DeregisterShellHookWindow(shell_hwnd);
            }
            if !shell_hwnd.0.is_null() {
                let _ = DestroyWindow(shell_hwnd);
            }
            WIN_HOOK_THREAD_ID.store(0, Ordering::SeqCst);
        })
        .ok()
}

/// Stops the `SetWinEventHook` message thread cleanly before closing its wake event handle.
pub fn stop_desktop_window_event_hook() {
    DESKTOP_WIN_EVENT_HANDLE.store(0, Ordering::SeqCst);
    let tid = WIN_HOOK_THREAD_ID.swap(0, Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
}

fn get_window_title(hwnd: HWND) -> String {
    unsafe {
        let len = GetWindowTextLengthW(hwnd);
        if len <= 0 {
            return String::new();
        }
        let mut buf = vec![0u16; (len + 1) as usize];
        let n = GetWindowTextW(hwnd, &mut buf);
        if n > 0 {
            String::from_utf16_lossy(&buf[..n as usize])
        } else {
            String::new()
        }
    }
}

fn get_window_class(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 128];
        let n = GetClassNameW(hwnd, &mut buf);
        if n > 0 {
            String::from_utf16_lossy(&buf[..n as usize])
        } else {
            String::new()
        }
    }
}

fn is_cloaked(hwnd: HWND) -> bool {
    unsafe {
        let mut cloaked: u32 = 0;
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_CLOAKED,
            &mut cloaked as *mut u32 as *mut _,
            std::mem::size_of::<u32>() as u32,
        )
        .is_ok()
            && cloaked != 0
    }
}

/// Recognizes well-known native main/chat window classes (WeChat 3.x/4.0, QQ NT/Classic, DingTalk,
/// Electron/Chromium, Qt) that often run frameless or use hidden framework owner windows.
pub fn is_known_main_app_class(cls: &str) -> bool {
    matches!(
        cls,
        "WeChatMainWndForPC"
            | "ChatWnd"
            | "WeChatLoginWndForPC"
            | "mmui::MainWindow"
            | "TXGuiFoundation"
            | "Chrome_WidgetWin_1"
            | "StandardFrame_DingTalk"
            | "OrpheusBrowserHost"
    ) || cls.ends_with("QWindowIcon")
        || cls.ends_with("QWindowOwnDCIcon")
}

/// Maps known tray-resident IM / chat executable stems to a canonical app group key so a tray-icon
/// click can wake the app's existing process instead of launching a duplicate instance.
pub fn tray_chat_group_for_exe_path(exe_path: &str) -> Option<&'static str> {
    let stem = std::path::Path::new(exe_path)
        .file_stem()
        .and_then(|s| s.to_str())?
        .trim()
        .to_ascii_lowercase();
    match stem.as_str() {
        "weixin" | "wechat" => Some("wechat"),
        "qq" | "qqnt" => Some("qq"),
        "tim" => Some("tim"),
        "dingtalk" => Some("dingtalk"),
        "feishu" | "lark" => Some("feishu"),
        "wxwork" => Some("wxwork"),
        "telegram" => Some("telegram"),
        "discord" => Some("discord"),
        "discorddevelopment" => Some("discorddevelopment"),
        "discordptb" => Some("discordptb"),
        "discordcanary" => Some("discordcanary"),
        "slack" => Some("slack"),
        _ => None,
    }
}

/// A background-resident chat entry offered as a one-click wake icon in Stage Wall's top HUD.
/// These are deliberately NOT window cards and never enter the cockpit window list.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundChatApp {
    pub group: &'static str,
    pub app_name: &'static str,
    pub exe_path: String,
}

/// Chat applications in v1.7.2's tray-wake scope keep a Stage Wall top-bar wake icon.
/// Ordinary tray-resident utilities (Steam, FanControl, Everything, ...) stay exclusively
/// in the system tray.
pub fn stage_tray_wake_chat(exe_path: &str) -> Option<(&'static str, &'static str)> {
    match tray_chat_group_for_exe_path(exe_path)? {
        "wechat" => Some(("wechat", "微信")),
        "qq" => Some(("qq", "QQ")),
        "tim" => Some(("tim", "TIM")),
        "dingtalk" => Some(("dingtalk", "钉钉")),
        "feishu" => Some(("feishu", "飞书")),
        "wxwork" => Some(("wxwork", "企业微信")),
        "telegram" => Some(("telegram", "Telegram")),
        "discord" => Some(("discord", "Discord")),
        "discorddevelopment" => Some(("discorddevelopment", "Discord Development")),
        "discordptb" => Some(("discordptb", "Discord PTB")),
        "discordcanary" => Some(("discordcanary", "Discord Canary")),
        "slack" => Some(("slack", "Slack")),
        _ => None,
    }
}

/// Display order of Stage Wall's top-bar background chat icons (matches v1.7.2's chat scope).
pub fn stage_tray_wake_rank(group: &str) -> u8 {
    match group {
        "wechat" => 0,
        "qq" => 1,
        "tim" => 2,
        "dingtalk" => 3,
        "feishu" => 4,
        "wxwork" => 5,
        "telegram" => 6,
        "discord" => 7,
        "discorddevelopment" => 7,
        "discordptb" => 7,
        "discordcanary" => 7,
        "slack" => 8,
        _ => u8::MAX,
    }
}

/// Whether the top-bar wake icon must remain available while a chat app already has a
/// visible window. Discord hosts all views in one window, so its icon is only needed while
/// fully backgrounded. QQ opens another conversation window per wake click; hiding its icon
/// after the first window appears removes the only consistent entry point for more windows.
pub fn stage_tray_wake_keeps_icon_with_visible_window(group: &str) -> bool {
    matches!(group, "qq")
}

/// Discovers hidden (`SW_HIDE`) main windows for background-resident chat apps whose group
/// has no visible window in `visible_windows`. Feeds Stage Wall's top wake icons only.
pub fn scan_background_tray_chat_apps(visible_windows: &[WindowInfo]) -> Vec<BackgroundChatApp> {
    let mut visible_groups: HashSet<&'static str> = HashSet::new();
    for w in visible_windows {
        if let Some((group, _)) = stage_tray_wake_chat(&w.exe_path) {
            visible_groups.insert(group);
        }
    }

    struct Ctx {
        self_pid: u32,
        visible_groups: HashSet<&'static str>,
        pid_exe_cache: HashMap<u32, String>,
        best_by_group: HashMap<&'static str, (i32, BackgroundChatApp)>,
    }

    unsafe extern "system" fn enum_hidden_cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lp.0 as *mut Ctx);
            if IsWindowVisible(hwnd).as_bool() {
                return BOOL(1);
            }
            let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
            if (style & WS_CHILD.0) != 0 {
                return BOOL(1);
            }
            // Fast pre-filter before any process query: most hidden HWNDs are 0x0 helpers.
            let iconic = IsIconic(hwnd).as_bool();
            let mut rc = RECT::default();
            let (rw, rh) = if GetWindowRect(hwnd, &mut rc).is_ok() {
                ((rc.right - rc.left).max(0), (rc.bottom - rc.top).max(0))
            } else {
                (0, 0)
            };
            if !iconic && (rw < 240 || rh < 160) {
                return BOOL(1);
            }

            let cls = get_window_class(hwnd);
            let cls_low = cls.to_ascii_lowercase();
            if cls_low.contains("trayicon")
                || cls_low.contains("messageonly")
                || cls_low.contains("tooltip")
                || cls_low == "ime"
                || cls_low == "msctfime ui"
                || cls_low == "gdi+ hook window class"
            {
                return BOOL(1);
            }

            let known_cls = is_known_main_app_class(&cls);
            let has_cap = (style & WS_CAPTION.0) == WS_CAPTION.0;
            let has_sysmenu = (style & WS_SYSMENU.0) != 0;
            if !known_cls && !(has_cap && has_sysmenu) {
                return BOOL(1);
            }

            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == ctx.self_pid {
                return BOOL(1);
            }
            let exe = ctx
                .pid_exe_cache
                .entry(pid)
                .or_insert_with(|| query_exe_path(pid))
                .clone();
            let Some((group, app_name)) = stage_tray_wake_chat(&exe) else {
                return BOOL(1);
            };
            if ctx.visible_groups.contains(group) {
                return BOOL(1);
            }

            let title = get_window_title(hwnd);
            if matches!(
                title.as_str(),
                "Default IME" | "MSCTFIME UI" | "GDI+ Window" | "Program Manager"
            ) {
                return BOOL(1);
            }
            if !hidden_main_window_is_safe(&cls, &title) {
                return BOOL(1);
            }

            let mut score = 100i32;
            if known_cls {
                score += 3_000;
            }
            if !title.is_empty() {
                score += 800;
            }
            if has_cap && has_sysmenu {
                score += 700;
            }
            if matches!(cls.as_str(), "WeChatMainWndForPC" | "mmui::MainWindow") {
                score += 1_500;
            }
            let area_bonus = ((rw as i64 * rh as i64).min(2_000_000) / 2_000) as i32;
            score += area_bonus;

            let replace = ctx
                .best_by_group
                .get(group)
                .is_none_or(|(best_s, _)| score > *best_s);
            if replace {
                ctx.best_by_group.insert(
                    group,
                    (
                        score,
                        BackgroundChatApp {
                            group,
                            app_name,
                            exe_path: exe,
                        },
                    ),
                );
            }
            BOOL(1)
        }
    }

    let mut ctx = Ctx {
        self_pid: unsafe { GetCurrentProcessId() },
        visible_groups,
        pid_exe_cache: HashMap::new(),
        best_by_group: HashMap::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(enum_hidden_cb), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    let mut out: Vec<BackgroundChatApp> = ctx.best_by_group.into_values().map(|(_, app)| app).collect();
    out.sort_by_key(|app| stage_tray_wake_rank(app.group));
    out
}

fn fullscreen_geometry(rect: ScreenRect, monitor: ScreenRect, maximized: bool, style: u32) -> bool {
    let covers = rect.left <= monitor.left + 2
        && rect.top <= monitor.top + 2
        && rect.right >= monitor.right - 2
        && rect.bottom >= monitor.bottom - 2;
    // A framed maximized desktop window can cover the monitor when the taskbar auto-hides
    // or an app ignores the reserved work area. It is still not an F11/borderless fullscreen.
    covers
        && !(maximized && (style & WS_CAPTION.0) == WS_CAPTION.0 && (style & WS_THICKFRAME.0) != 0)
}

fn visible_window_rect(hwnd: HWND) -> Option<ScreenRect> {
    unsafe {
        let mut rect = RECT::default();
        if DwmGetWindowAttribute(
            hwnd,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut rect as *mut _ as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_err()
            && GetWindowRect(hwnd, &mut rect).is_err()
        {
            return None;
        }
        Some(ScreenRect {
            left: rect.left,
            top: rect.top,
            right: rect.right,
            bottom: rect.bottom,
        })
    }
}

pub(crate) fn hidden_main_window_is_safe(class: &str, title: &str) -> bool {
    let title = title.trim();
    let title_low = title.to_ascii_lowercase();
    if title_low.contains("wails_hidden")
        || matches!(
            title,
            "Default IME" | "MSCTFIME UI" | "GDI+ Window" | "Program Manager"
        )
    {
        return false;
    }
    // Generic Chromium/Qt classes are also used for invisible renderer/utility hosts.
    // Only app-specific main-window classes may be restored without a window title.
    !title.is_empty()
        || matches!(
            class,
            "WeChatMainWndForPC"
                | "WeChatLoginWndForPC"
                | "mmui::MainWindow"
                | "TXGuiFoundation"
                | "StandardFrame_DingTalk"
        )
}

pub fn scan_desktop_windows(
    own_hwnds: &HashSet<isize>,
    top_bar_h: i32,
    dock_zone_h: i32,
) -> WindowScanResult {
    let (mon_rect, _) = get_primary_monitor_rects();
    let primary_hmon = unsafe { MonitorFromPoint(POINT::default(), MONITOR_DEFAULTTOPRIMARY) };
    let self_pid = unsafe { GetCurrentProcessId() };
    let fg_hwnd = unsafe { GetForegroundWindow() };
    let fg_id = hwnd_to_isize(fg_hwnd);
    let fg_root_owner = if !fg_hwnd.0.is_null() {
        hwnd_to_isize(unsafe { GetAncestor(fg_hwnd, GA_ROOTOWNER) })
    } else {
        0
    };

    struct EnumCtx<'a> {
        self_pid: u32,
        own_hwnds: &'a HashSet<isize>,
        fg_id: isize,
        fg_root_owner: isize,
        mon_rect: ScreenRect,
        primary_hmon: HMONITOR,
        top_bar_h: i32,
        dock_zone_h: i32,
        windows: Vec<WindowInfo>,
        primary_has_maximized: bool,
        foreground_overlaps_menubar: bool,
        dock_overlapped: bool,
        fullscreen_active: bool,
        saw_cloaked: bool,
    }

    unsafe extern "system" fn enum_proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lparam.0 as *mut EnumCtx);
            let hid = hwnd_to_isize(hwnd);
            if ctx.own_hwnds.contains(&hid) || !IsWindowVisible(hwnd).as_bool() {
                return BOOL(1);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == ctx.self_pid {
                return BOOL(1);
            }

            let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
            if (style & WS_CHILD.0) != 0 {
                return BOOL(1);
            }
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            if (ex & WS_EX_TOOLWINDOW.0) != 0 && (ex & WS_EX_APPWINDOW.0) == 0 {
                return BOOL(1);
            }
            if (ex & WS_EX_NOACTIVATE.0) != 0 && (ex & WS_EX_APPWINDOW.0) == 0 {
                return BOOL(1);
            }
            // Filter click-through HUD overlays (e.g., GamePP / RTSS / FPS monitors / desktop lyrics)
            if (ex & WS_EX_LAYERED.0) != 0
                && (ex & WS_EX_TRANSPARENT.0) != 0
                && (ex & WS_EX_APPWINDOW.0) == 0
            {
                return BOOL(1);
            }
            // Filter completely invisible (alpha == 0) layered overlay host windows
            if (ex & WS_EX_LAYERED.0) != 0 {
                let mut alpha: u8 = 255;
                let mut lwa_flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
                if GetLayeredWindowAttributes(hwnd, None, Some(&mut alpha), Some(&mut lwa_flags))
                    .is_ok()
                    && (lwa_flags.0 & LWA_ALPHA.0) != 0
                    && alpha == 0
                {
                    return BOOL(1);
                }
            }
            let cls = get_window_class(hwnd);
            let known_app_cls = is_known_main_app_class(&cls);
            // Filter borderless topmost desktop HUD widgets without caption or resize frame
            // (GamePP hardware monitor bar, RTSS OSD, floating desktop balls/lyrics),
            // while NEVER dropping pinned frameless main windows like WeChat 4.0 / QQ NT!
            if (ex & WS_EX_TOPMOST.0) != 0
                && (style & WS_CAPTION.0) == 0
                && (style & WS_THICKFRAME.0) == 0
                && (ex & WS_EX_APPWINDOW.0) == 0
                && !known_app_cls
            {
                let mut tmp_rc = RECT::default();
                let large_main_win = GetWindowRect(hwnd, &mut tmp_rc).is_ok()
                    && (tmp_rc.right - tmp_rc.left) >= 360
                    && (tmp_rc.bottom - tmp_rc.top) >= 260;
                if !large_main_win {
                    return BOOL(1);
                }
            }
            if let Ok(owner) = GetWindow(hwnd, GW_OWNER) {
                if !owner.0.is_null() && (ex & WS_EX_APPWINDOW.0) == 0 {
                    // Keep Delphi VCL main TForms (AIDA64/Total Commander) AND Qt/IM chat
                    // windows (WeChat 4.0 `Weixin.exe`, WeChat 3.x, QQ classic, DingTalk) whose
                    // framework owner is hidden — NEVER generic Chromium/Electron sub-popups!
                    let delphi_main = get_window_class(owner) == "TApplication"
                        && !IsIconic(owner).as_bool()
                        && (style & WS_CAPTION.0) != 0;
                    let im_framework_main = (matches!(
                        cls.as_str(),
                        "WeChatMainWndForPC"
                            | "ChatWnd"
                            | "WeChatLoginWndForPC"
                            | "mmui::MainWindow"
                            | "TXGuiFoundation"
                            | "StandardFrame_DingTalk"
                    ) || cls.ends_with("QWindowIcon")
                        || cls.ends_with("QWindowOwnDCIcon"))
                        && !IsWindowVisible(owner).as_bool();
                    if !delphi_main && !im_framework_main {
                        return BOOL(1);
                    }
                }
            }
            if matches!(
                cls.as_str(),
                "Progman"
                    | "WorkerW"
                    | "Shell_TrayWnd"
                    | "Shell_SecondaryTrayWnd"
                    | "Windows.UI.Core.CoreWindow"
                    | "ApplicationFrameInputSinkWindow"
                    | "IME"
                    | "MSCTFIME UI"
                    | "GDI+ Hook Window Class"
                    | "EdgeUiInputTopWndClass"
                    | "NativeHWNDHost"
                    | "Windows.UI.Input.InputSite.WindowClass"
            ) {
                return BOOL(1);
            }

            let title = get_window_title(hwnd);
            if title.is_empty() {
                return BOOL(1);
            }
            let title_low = title.to_ascii_lowercase();
            // Never list/focus internal hidden framework helper windows (e.g. Wails v3's `__wails_hidden_main_window` used by Arke!)
            if title_low.starts_with("__wails_hidden")
                || title_low.contains("wails_hidden")
                || matches!(
                    title.as_str(),
                    "Default IME"
                        | "MSCTFIME UI"
                        | "Program Manager"
                        | "Windows Input Experience"
                        | "Microsoft Text Input Application"
                )
            {
                return BOOL(1);
            }

            let minimized = IsIconic(hwnd).as_bool();
            let maximized = IsZoomed(hwnd).as_bool();
            let mut rc = RECT::default();
            let rect = if GetWindowRect(hwnd, &mut rc).is_ok() {
                Some(ScreenRect {
                    left: rc.left,
                    top: rc.top,
                    right: rc.right,
                    bottom: rc.bottom,
                })
            } else {
                None
            };

            // Ignore tiny helpers and the -32000 parking coordinates Windows uses for
            // minimized/withdrawn windows. A real visible app window parked somewhat
            // off-screen (e.g. Chrome at -21333) must stay in the snapshot so the Dock
            // still sees the app as running and can bring it back instead of launching it.
            if rect.is_some_and(|r| window_rect_is_ignorable_helper(r, minimized)) {
                return BOOL(1);
            }

            let frame = cls == "ApplicationFrameWindow";
            let exe_path = if frame {
                packaged_frame_app_id(hwnd).map(|id| format!("shell:AppsFolder\\{id}"))
                    .unwrap_or_else(|| query_exe_path(pid))
            } else {
                query_exe_path(pid)
            };
            let is_borderless_or_topmost = (style & WS_CAPTION.0) == 0
                || (ex & WS_EX_TOPMOST.0) != 0
                || (ex & WS_EX_TRANSPARENT.0) != 0;
            if is_known_hud_overlay_window(&exe_path, &cls, &title, is_borderless_or_topmost) {
                return BOOL(1);
            }
            // Only listable windows should trigger a rescan. Cloaked windows
            // contribute no visible coverage to the Dock or menu bar.
            if is_cloaked(hwnd) {
                ctx.saw_cloaked = true;
                return BOOL(1);
            }

            if !minimized {
                if let Some(r) = rect {
                    let visible_rect = visible_window_rect(hwnd).unwrap_or(r);
                    let is_true_fullscreen = fullscreen_geometry(visible_rect, ctx.mon_rect, maximized, style);
                    if maximized && ctx.top_bar_h > 0 && (hid == ctx.fg_id || hid == ctx.fg_root_owner)
                        && MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) == ctx.primary_hmon
                        && visible_rect.top < ctx.mon_rect.top + ctx.top_bar_h - 4
                    {
                        ctx.foreground_overlaps_menubar = true;
                    }
                    if is_true_fullscreen && (hid == ctx.fg_id || (ctx.fg_root_owner != 0 && hid == ctx.fg_root_owner)) {
                        ctx.fullscreen_active = true;
                    }
                    let cov = evaluate_window_coverage(
                        r,
                        maximized,
                        ctx.mon_rect,
                        ctx.top_bar_h,
                        ctx.dock_zone_h,
                        None,
                    );
                    if cov.touches_top_maximized {
                        ctx.primary_has_maximized = true;
                    }
                    if cov.overlaps_dock {
                        ctx.dock_overlapped = true;
                    }
                }
            }

            // Windows' own AppUserModel declarations identify which app a window belongs to
            // and what to pin/relaunch, even when the visible window is hosted by a helper exe.
            let identity = window_app_identity(hid);
            let declared_name = identity.relaunch_display_name.trim();
            let declared_name_is_literal = !declared_name.is_empty()
                && !declared_name.starts_with('@')
                && !declared_name.to_ascii_lowercase().starts_with("ms-resource:");
            let app_name = if frame {
                title.clone()
            } else if declared_name_is_literal {
                declared_name.to_string()
            } else {
                friendly_app_name(&exe_path, &title)
            };

            ctx.windows.push(WindowInfo {
                hwnd: hid,
                pid,
                title,
                exe_path,
                app_name,
                relaunch_exe: identity.relaunch_exe,
                app_user_model_id: identity.app_user_model_id,
                minimized,
                maximized,
                rect,
                is_active: hid == ctx.fg_id,
            });
            BOOL(1)
        }
    }

    let mut ctx = EnumCtx {
        self_pid,
        own_hwnds,
        fg_id,
        fg_root_owner,
        mon_rect,
        primary_hmon,
        top_bar_h,
        dock_zone_h,
        windows: Vec::with_capacity(32),
        primary_has_maximized: false,
        foreground_overlaps_menubar: false,
        dock_overlapped: false,
        fullscreen_active: false,
        saw_cloaked: false,
    };

    unsafe {
        let _ = EnumWindows(Some(enum_proc), LPARAM(&mut ctx as *mut EnumCtx as isize));

        // Only treat true exclusive D3D fullscreen games as fullscreen (NEVER QUNS_BUSY, which triggers falsely
        // on normal Win10 desktop/video/notification states and causes shell hide/show flickering!)
        if let Ok(state) = SHQueryUserNotificationState() {
            if state == QUNS_RUNNING_D3D_FULL_SCREEN {
                let fg_cls = get_window_class(fg_hwnd);
                let fg_style = GetWindowLongPtrW(fg_hwnd, GWL_STYLE) as u32;
                let on_primary_fullscreen = visible_window_rect(fg_hwnd).is_some_and(|rect| {
                    fullscreen_geometry(rect, mon_rect, IsZoomed(fg_hwnd).as_bool(), fg_style)
                });
                if on_primary_fullscreen && fg_cls != "Progman" && fg_cls != "WorkerW" && !own_hwnds.contains(&fg_id) {
                    ctx.fullscreen_active = true;
                }
            }
        }
    }

    let active_class = get_window_class(fg_hwnd);
    let active_exe_path = unsafe {
        let mut pid = 0;
        GetWindowThreadProcessId(fg_hwnd, Some(&mut pid));
        query_exe_path(pid)
    };
    let (active_app_name, active_window_title) = ctx
        .windows
        .iter()
        .find(|w| w.hwnd == fg_id)
        .map(|w| (w.app_name.clone(), w.title.clone()))
        .unwrap_or_else(|| {
            if matches!(active_class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd") {
                ("访达".into(), String::new())
            } else {
                let title = get_window_title(fg_hwnd);
                (friendly_app_name(&active_exe_path, &title), title)
            }
        });

    WindowScanResult {
        windows: ctx.windows,
        saw_cloaked: ctx.saw_cloaked,
        active_hwnd: fg_id,
        active_class,
        active_exe_path,
        active_app_name,
        active_window_title,
        fullscreen_active: ctx.fullscreen_active,
        primary_has_maximized: ctx.primary_has_maximized,
        foreground_overlaps_menubar: ctx.foreground_overlaps_menubar,
        dock_overlapped: ctx.dock_overlapped,
    }
}

pub fn is_window_foreground(hwnd_id: isize) -> bool {
    if hwnd_id == 0 {
        return false;
    }
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        let fg = GetForegroundWindow();
        if fg == hwnd {
            return true;
        }
        let popup = GetLastActivePopup(hwnd);
        !popup.0.is_null() && fg == popup
    }
}

/// True when the shell's current foreground window belongs to `process_id`.
///
/// Some apps (e.g. Qt apps with a separate always-on-top overlay tool window) can own the
/// foreground through a window that is not their listed main window. Treating the app as
/// foreground by process lets a second Dock click minimize its main window instead of only
/// raising it again.
pub fn is_process_foreground(process_id: u32) -> bool {
    if process_id == 0 {
        return false;
    }
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return false;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut pid));
        pid == process_id
    }
}

/// HWND of the current foreground window (0 when there is none).
pub fn foreground_window_hwnd() -> isize {
    unsafe { hwnd_to_isize(GetForegroundWindow()) }
}

/// Live minimized state of a window. A Dock entry carries the state from the last scan,
/// which can lag a restore by one debounce interval — the click toggle must use the live one.
pub fn is_window_minimized(hwnd_id: isize) -> bool {
    if hwnd_id == 0 {
        return false;
    }
    unsafe { IsIconic(hwnd_from_isize(hwnd_id)).as_bool() }
}

/// Minimized windows retain WS_VISIBLE. A client that cleared it owns its hidden
/// state, even if it had previously been minimized and still reports IsIconic.
pub fn is_live_app_window(hwnd_id: isize, process_id: u32) -> bool {
    let hwnd = hwnd_from_isize(hwnd_id);
    window_belongs_to_process(hwnd_id, process_id)
        && unsafe { IsWindowVisible(hwnd).as_bool() }
        && !is_cloaked(hwnd)
}

pub fn window_process_id(hwnd_id: isize) -> u32 {
    let mut owner = 0;
    unsafe { GetWindowThreadProcessId(hwnd_from_isize(hwnd_id), Some(&mut owner)) };
    owner
}

pub fn window_belongs_to_process(hwnd_id: isize, process_id: u32) -> bool {
    process_id != 0 && window_process_id(hwnd_id) == process_id
}

/// Returns `true` if MacDesk is currently running with Administrator elevation.
pub fn is_current_process_elevated() -> bool {
    static ELEVATED: OnceLock<bool> = OnceLock::new();
    *ELEVATED.get_or_init(|| unsafe {
        let mut token = HANDLE::default();
        if OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token).is_err() {
            return false;
        }
        let mut elev = TOKEN_ELEVATION::default();
        let mut ret_len = 0u32;
        let ok = GetTokenInformation(
            token,
            TokenElevation,
            Some(&mut elev as *mut TOKEN_ELEVATION as *mut _),
            std::mem::size_of::<TOKEN_ELEVATION>() as u32,
            &mut ret_len,
        )
        .is_ok();
        let _ = CloseHandle(token);
        ok && elev.TokenIsElevated != 0
    })
}

/// Checks whether the target window belongs to a higher-privilege (Administrator) process.
fn is_hwnd_elevated(hwnd: HWND) -> bool {
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 {
            return false;
        }
        let Ok(proc) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return !is_current_process_elevated();
        };
        let mut token = HANDLE::default();
        let elevated = if OpenProcessToken(proc, TOKEN_QUERY, &mut token).is_ok() {
            let mut elev = TOKEN_ELEVATION::default();
            let mut ret_len = 0u32;
            let ok = GetTokenInformation(
                token,
                TokenElevation,
                Some(&mut elev as *mut TOKEN_ELEVATION as *mut _),
                std::mem::size_of::<TOKEN_ELEVATION>() as u32,
                &mut ret_len,
            )
            .is_ok();
            let _ = CloseHandle(token);
            ok && elev.TokenIsElevated != 0
        } else {
            !is_current_process_elevated()
        };
        let _ = CloseHandle(proc);
        elevated
    }
}

/// Launches a new elevated instance of the current executable via Windows' standard UAC prompt.
/// Returns `true` if the user accepted UAC and the new elevated process was started.
pub fn relaunch_as_admin(args: &str) -> bool {
    let Ok(exe) = std::env::current_exe() else {
        return false;
    };
    let verb = to_wide("runas");
    let file = to_wide(&exe.to_string_lossy());
    let params = to_wide(args);
    unsafe {
        let res = ShellExecuteW(
            None,
            PCWSTR(verb.as_ptr()),
            PCWSTR(file.as_ptr()),
            if args.is_empty() {
                PCWSTR::null()
            } else {
                PCWSTR(params.as_ptr())
            },
            PCWSTR::null(),
            SW_SHOWNORMAL,
        );
        (res.0 as isize) > 32
    }
}

/// For Delphi VCL apps (e.g. AIDA64, Total Commander, Cheat Engine) whose taskbar window is a
/// hidden `0x0` `TApplication` owner window, locates the owned main `TForm` window so restoring
/// from the Dock brings the real GUI window back cleanly!
fn find_delphi_owned_main_form(app_hwnd: HWND) -> Option<HWND> {
    struct Ctx {
        owner: HWND,
        pid: u32,
        best: HWND,
        best_score: i32,
    }
    unsafe extern "system" fn enum_cb(w: HWND, lp: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lp.0 as *mut Ctx);
            if w == ctx.owner {
                return BOOL(1);
            }
            let mut p = 0u32;
            GetWindowThreadProcessId(w, Some(&mut p));
            if p != ctx.pid {
                return BOOL(1);
            }
            let Ok(own) = GetWindow(w, GW_OWNER) else {
                return BOOL(1);
            };
            if own != ctx.owner {
                return BOOL(1);
            }
            let style = GetWindowLongPtrW(w, GWL_STYLE) as u32;
            let ex = GetWindowLongPtrW(w, GWL_EXSTYLE) as u32;
            if (style & WS_CHILD.0) != 0 || (ex & WS_EX_TOOLWINDOW.0) != 0 {
                return BOOL(1);
            }
            let title = get_window_title(w);
            let mut rc = RECT::default();
            let area_ok = GetWindowRect(w, &mut rc).is_ok()
                && (rc.right - rc.left) >= 120
                && (rc.bottom - rc.top) >= 80;
            let mut score = 0;
            if !title.is_empty() {
                score += 4;
            }
            if (style & WS_CAPTION.0) != 0 {
                score += 3;
            }
            if area_ok {
                score += 2;
            }
            if IsWindowVisible(w).as_bool() {
                score += 1;
            }
            if score > ctx.best_score {
                ctx.best_score = score;
                ctx.best = w;
            }
            BOOL(1)
        }
    }
    let mut pid = 0u32;
    unsafe {
        GetWindowThreadProcessId(app_hwnd, Some(&mut pid));
        if pid == 0 {
            return None;
        }
        let mut ctx = Ctx {
            owner: app_hwnd,
            pid,
            best: HWND::default(),
            best_score: 0,
        };
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut Ctx as isize));
        if ctx.best.0.is_null() {
            None
        } else {
            Some(ctx.best)
        }
    }
}

unsafe fn restore_iconic_or_hidden_hwnd(w: HWND) {
    unsafe {
        if w.0.is_null() || !IsWindow(Some(w)).as_bool() {
            return;
        }
        let hung = IsHungAppWindow(w).as_bool();
        let iconic = IsIconic(w).as_bool();
        if iconic {
            let mut placement = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            let restore_maximized = GetWindowPlacement(w, &mut placement).is_ok()
                && ((placement.flags.0 & WPF_RESTORETOMAXIMIZED.0) != 0
                    || placement.showCmd == SW_SHOWMAXIMIZED.0 as u32);
            // SW_RESTORE honors Windows' saved maximize state. A second SC_RESTORE/OpenIcon
            // can run after restoration and turn that maximized window back into a normal one.
            // Only the hidden Delphi TApplication owner needs the VCL compatibility messages.
            if !restore_maximized && get_window_class(w) == "TApplication" {
                let _ = PostMessageW(Some(w), WM_SYSCOMMAND, WPARAM(SC_RESTORE as usize), LPARAM(0));
                if !hung {
                    let _ = OpenIcon(w);
                }
            }
            let _ = ShowWindowAsync(w, SW_RESTORE);
        } else if !IsWindowVisible(w).as_bool() {
            let _ = ShowWindowAsync(w, SW_SHOW);
        }
    }
}

// Parallel AttachThreadInput calls can interfere with each other's foreground
// handoff. Only workers without windows may wait here, since the lock holder
// may need the UI thread to process messages to finish its handoff.
static FOCUS_SERIAL: Mutex<()> = Mutex::new(());

/// Activate immediately when possible. A busy worker may need this window thread
/// to pump messages, so queue competing requests instead of blocking or overlapping.
/// `false` reports an immediate elevation failure. `true` includes queued requests.
/// Use `focus_window_async` when the caller needs the eventual result.
pub fn focus_window(hwnd_id: isize) -> bool {
    let Some(_guard) = FOCUS_SERIAL.try_lock() else {
        focus_window_async(hwnd_id, |_| {});
        return true;
    };
    focus_window_inner(hwnd_id, false)
}

/// Serializes background activations. Only call on a worker that owns no windows.
/// Returns the same result as [`focus_window`].
pub(crate) fn focus_window_serial(hwnd_id: isize) -> bool {
    let _guard = FOCUS_SERIAL.lock();
    focus_window_inner(hwnd_id, true)
}

/// Recheck after acquiring the lock. The client can hide or replace a window
/// between enumeration and a previous foreground handoff finishing.
pub(crate) fn focus_live_app_window(
    hwnd_id: isize,
    pid: u32,
    monitor: Option<ScreenRect>,
) -> Option<bool> {
    let _guard = FOCUS_SERIAL.lock();
    if !is_live_app_window(hwnd_id, pid) {
        return None;
    }
    // A window parked outside every display has no usable "current monitor"; bring it to
    // the primary work area even when the caller did not pin a target monitor.
    let monitor = monitor.or_else(|| {
        window_is_entirely_offscreen(hwnd_id).then(|| get_primary_monitor_rects().0)
    });
    let transfer = monitor.filter(|&rect| !window_is_on_monitor(hwnd_id, rect));
    if let Some(rect) = transfer {
        move_window_to_monitor(hwnd_id, rect);
        if !is_live_app_window(hwnd_id, pid) {
            return None;
        }
    }
    // Chrome/Edge can end up with a tiny normal window (e.g. inherited 645x88 from a
    // previously off-screen window) showing only browser chrome and no web content
    // (BUGS.md #92/#93). Repair only the window that is actually being activated, and only
    // on missing-content evidence; user-resized and app-mode windows keep their geometry.
    let _ = repair_broken_browser_window(hwnd_id, pid, monitor);
    let _ = unsafe { AllowSetForegroundWindow(pid) };
    let ok = focus_window_inner(hwnd_id, false);
    if !is_live_app_window(hwnd_id, pid) {
        return None;
    }
    if let Some(rect) = transfer.filter(|_| ok) {
        correct_monitor_for_process(hwnd_id, pid, rect);
    }
    Some(ok)
}

fn browser_exe_path(path: &str) -> bool {
    let exe = path.trim().to_ascii_lowercase();
    [
        "chrome.exe",
        "msedge.exe",
        "brave.exe",
        "chromium.exe",
        "opera.exe",
        "vivaldi.exe",
    ]
    .iter()
    .any(|name| exe.ends_with(name))
}

// Browser-window repair thresholds and targets are DPI-independent logical pixels (DIP,
// 1/96 inch). MacDesk runs as Per-Monitor DPI v2 (see macdesk-app main), so `GetWindowRect`
// and monitor rectangles are physical pixels; they are converted to DIP with the effective
// DPI of the window's monitor before comparing. The original repair was validated only on a
// single 4K display, so non-100% scaling, low-resolution and mixed-DPI layouts were not
// exercised then.
const BROWSER_REPAIR_TARGET_WIDTH_DIP: f32 = 1100.0;
const BROWSER_REPAIR_TARGET_HEIGHT_DIP: f32 = 760.0;
/// Outer rectangles below this logical size are probed for missing web content. The range
/// deliberately includes legitimately small windows; the content probe makes the decision.
const BROWSER_CANDIDATE_WIDTH_DIP: f32 = 480.0;
const BROWSER_CANDIDATE_HEIGHT_DIP: f32 = 300.0;
/// A visible Chromium render-widget child shorter than this has no usable web content.
const BROWSER_MIN_CONTENT_HEIGHT_DIP: f32 = 48.0;
/// Without content-probe evidence, only repair unmistakably unusable strips.
const BROWSER_FALLBACK_WIDTH_DIP: f32 = 220.0;
const BROWSER_FALLBACK_HEIGHT_DIP: f32 = 140.0;

fn px_to_dip(px: i32, dpi: u32) -> f32 {
    px as f32 * 96.0 / dpi.max(1) as f32
}

fn dip_to_px(dip: f32, dpi: u32) -> i32 {
    (dip * dpi.max(1) as f32 / 96.0).round() as i32
}

/// Physical-pixel measurements of one browser window plus its monitor DPI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct BrowserWindowMetrics {
    outer_width_px: i32,
    outer_height_px: i32,
    /// Height in physical pixels of the tallest visible Chromium render-widget child.
    /// `None` means the probe could not run (no recognizable render-widget child).
    render_content_height_px: Option<i32>,
    dpi: u32,
}

/// True only when a Chromium-family browser window has collapsed to browser chrome with no
/// usable web content. Outer size alone never condemns a window: normal user-resized windows
/// (e.g. 1000x280 or 400x700 DIP) and app-mode/PWA windows have a tall render widget and are
/// left untouched. When the content probe is unavailable, only an unmistakable strip is
/// repaired; merely small or uncertain windows are not touched.
fn browser_window_needs_repair(metrics: BrowserWindowMetrics) -> bool {
    let outer_w_dip = px_to_dip(metrics.outer_width_px.max(0), metrics.dpi);
    let outer_h_dip = px_to_dip(metrics.outer_height_px.max(0), metrics.dpi);
    let candidate =
        outer_w_dip < BROWSER_CANDIDATE_WIDTH_DIP || outer_h_dip < BROWSER_CANDIDATE_HEIGHT_DIP;
    if !candidate {
        return false;
    }
    match metrics.render_content_height_px {
        Some(content_px) => {
            px_to_dip(content_px.max(0), metrics.dpi) < BROWSER_MIN_CONTENT_HEIGHT_DIP
        }
        None => {
            outer_w_dip < BROWSER_FALLBACK_WIDTH_DIP || outer_h_dip < BROWSER_FALLBACK_HEIGHT_DIP
        }
    }
}

/// Physical repair rectangle `(left, top, width, height)` for a collapsed browser window.
/// The 1100x760 DIP target is converted with the monitor DPI and capped to the work area;
/// the current outer size is never reduced. An origin already on the work area is kept
/// (clamped so the enlarged window remains inside it); otherwise the window is centered
/// within the work area.
fn browser_repair_target_rect(
    work: ScreenRect,
    dpi: u32,
    current_left: i32,
    current_top: i32,
    current_width: i32,
    current_height: i32,
) -> (i32, i32, i32, i32) {
    let work_w = work.width().max(1);
    let work_h = work.height().max(1);
    let desired_w = dip_to_px(BROWSER_REPAIR_TARGET_WIDTH_DIP, dpi).max(1);
    let desired_h = dip_to_px(BROWSER_REPAIR_TARGET_HEIGHT_DIP, dpi).max(1);
    let width = current_width.max(desired_w).clamp(1, work_w);
    let height = current_height.max(desired_h).clamp(1, work_h);
    let origin_on_work = current_left >= work.left
        && current_left < work.right
        && current_top >= work.top
        && current_top < work.bottom;
    let left = if origin_on_work {
        current_left.clamp(work.left, work.right - width)
    } else {
        work.left + (work_w - width) / 2
    };
    let top = if origin_on_work {
        current_top.clamp(work.top, work.bottom - height)
    } else {
        work.top + (work_h - height) / 2
    };
    (left, top, width, height)
}

/// Height in physical pixels of the tallest visible Chromium render-widget child, if any.
/// RenderWidgetHost children are the real web-content surface; the tab strip, toolbar and
/// other browser UI are sibling child windows, so their height is not mistaken for content.
/// Returns `None` when no recognizable render-widget class exists (probe unavailable).
fn chromium_render_widget_height_px(hwnd: HWND) -> Option<i32> {
    struct Ctx {
        found: bool,
        measured: bool,
        tallest_visible_px: i32,
    }
    unsafe extern "system" fn enum_child(child: HWND, lparam: LPARAM) -> BOOL {
        let ctx = unsafe { &mut *(lparam.0 as *mut Ctx) };
        let class = get_window_class(child).to_ascii_lowercase();
        if !class.contains("renderwidgethost") {
            return BOOL(1);
        }
        unsafe {
            ctx.found = true;
            let mut rc = RECT::default();
            if GetWindowRect(child, &mut rc).is_ok() {
                ctx.measured = true;
                // A hidden render widget paints no content even if it keeps a stale rect.
                let height = if IsWindowVisible(child).as_bool() {
                    (rc.bottom - rc.top).max(0)
                } else {
                    0
                };
                ctx.tallest_visible_px = ctx.tallest_visible_px.max(height);
            }
        }
        BOOL(1)
    }
    let mut ctx = Ctx {
        found: false,
        measured: false,
        tallest_visible_px: 0,
    };
    unsafe {
        let _ = EnumChildWindows(
            Some(hwnd),
            Some(enum_child),
            LPARAM(&mut ctx as *mut Ctx as isize),
        );
    }
    (ctx.found && ctx.measured).then_some(ctx.tallest_visible_px)
}

/// Undocked Chromium DevTools are ordinary top-level windows; skip them by their title.
/// A localized title not listed here is still protected by the content probe because
/// DevTools renders real content of its own.
fn browser_window_title_is_devtools(title: &str) -> bool {
    let lower = title.to_ascii_lowercase();
    lower.contains("devtools")
        || lower.contains("developer tools")
        || title.contains("开发者工具")
        || title.contains("開發者工具")
        || title.contains("開発者ツール")
}

/// Work area and effective DPI for the monitor a repair should target: the pinned target
/// monitor when `focus_live_app_window` has one, otherwise the window's current monitor.
fn repair_monitor_geometry(hwnd: HWND, monitor_hint: Option<ScreenRect>) -> (ScreenRect, u32) {
    use windows::Win32::UI::HiDpi::{GetDpiForMonitor, GetDpiForWindow, MDT_EFFECTIVE_DPI};

    let hmon = monitor_hint
        .and_then(monitor_handle)
        .unwrap_or_else(|| unsafe { MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST) });
    let mut info = MONITORINFO {
        cbSize: std::mem::size_of::<MONITORINFO>() as u32,
        ..Default::default()
    };
    let work = if unsafe { GetMonitorInfoW(hmon, &mut info) }.as_bool() {
        let r = info.rcWork;
        ScreenRect {
            left: r.left,
            top: r.top,
            right: r.right,
            bottom: r.bottom,
        }
    } else {
        window_monitor_work_area(hwnd_to_isize(hwnd))
    };
    let mut dpi_x = 0u32;
    let mut dpi_y = 0u32;
    let mut dpi =
        if unsafe { GetDpiForMonitor(hmon, MDT_EFFECTIVE_DPI, &mut dpi_x, &mut dpi_y) }.is_ok() {
            dpi_x
        } else {
            0
        };
    if dpi == 0 {
        dpi = unsafe { GetDpiForWindow(hwnd) };
    }
    (work, if dpi == 0 { 96 } else { dpi })
}

/// Repairs one specific Chromium-family top-level window in place when it is a collapsed
/// strip with no usable web content. Returns true only when `SetWindowPos` resized it.
fn repair_broken_browser_hwnd(hwnd: HWND, monitor_hint: Option<ScreenRect>) -> bool {
    unsafe {
        if !IsWindow(Some(hwnd)).as_bool() || !IsWindowVisible(hwnd).as_bool() {
            return false;
        }
        if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() || is_cloaked(hwnd) {
            return false;
        }
        let style = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        let ex_style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        // Skip tool/topmost helper windows, child windows and popups (WS_POPUP), plus owned
        // windows (page popups and auxiliary frames); none of them is the browser frame.
        if style & (WS_CHILD.0 | WS_POPUP.0) != 0
            || ex_style & (WS_EX_TOOLWINDOW.0 | WS_EX_TOPMOST.0) != 0
        {
            return false;
        }
        if GetWindow(hwnd, GW_OWNER)
            .map(|owner| !owner.0.is_null())
            .unwrap_or(false)
        {
            return false;
        }
        if browser_window_title_is_devtools(&get_window_title(hwnd)) {
            return false;
        }
        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc).is_err() {
            return false;
        }
        let outer_width_px = rc.right - rc.left;
        let outer_height_px = rc.bottom - rc.top;
        let (work, dpi) = repair_monitor_geometry(hwnd, monitor_hint);
        let metrics = BrowserWindowMetrics {
            outer_width_px,
            outer_height_px,
            render_content_height_px: chromium_render_widget_height_px(hwnd),
            dpi,
        };
        if !browser_window_needs_repair(metrics) {
            return false;
        }
        let (left, top, width, height) =
            browser_repair_target_rect(work, dpi, rc.left, rc.top, outer_width_px, outer_height_px);
        SetWindowPos(
            hwnd,
            None,
            left,
            top,
            width,
            height,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )
        .is_ok()
    }
}

/// Repairs only the browser window the user is activating, never every window of the
/// process. Non-Chromium processes and foreign windows are ignored.
fn repair_broken_browser_window(
    hwnd_id: isize,
    pid: u32,
    monitor_hint: Option<ScreenRect>,
) -> bool {
    if !browser_exe_path(&query_exe_path(pid)) {
        return false;
    }
    if window_process_id(hwnd_id) != pid {
        return false;
    }
    repair_broken_browser_hwnd(hwnd_from_isize(hwnd_id), monitor_hint)
}

/// The activation itself, shared by `focus_window` and `focus_window_serial`.
fn focus_window_inner(hwnd_id: isize, allow_hidden: bool) -> bool {
    unsafe {
        let base_hwnd = hwnd_from_isize(hwnd_id);
        if !IsWindow(Some(base_hwnd)).as_bool() {
            return true;
        }

        // 1. Handle Delphi VCL `TApplication` owner & owned-window chains cleanly (e.g. AIDA64!)
        let base_cls = get_window_class(base_hwnd);
        if base_cls == "ApplicationFrameWindow" && IsIconic(base_hwnd).as_bool() {
            let app_id = packaged_frame_app_id(base_hwnd);
            restore_iconic_or_hidden_hwnd(base_hwnd);
            if let Some(id) = app_id {
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(450));
                    let frame = hwnd_from_isize(hwnd_id);
                    if IsWindow(Some(frame)).as_bool()
                        && !IsIconic(frame).as_bool()
                        && !packaged_frame_has_content(frame)
                    {
                        let _ = crate::launch::launch(&format!("shell:AppsFolder\\{id}"), "");
                    }
                });
            }
            // The frame owns the foreground transition. Raising the host with SWP_SHOWWINDOW
            // before its client wakes can expose an empty UWP frame.
            let _ = SetForegroundWindow(base_hwnd);
            return true;
        }
        let owner_opt = GetWindow(base_hwnd, GW_OWNER)
            .ok()
            .filter(|h| !h.0.is_null() && *h != base_hwnd && IsWindow(Some(*h)).as_bool());
        let root_owner_opt = {
            let ro = GetAncestor(base_hwnd, GA_ROOTOWNER);
            if !ro.0.is_null() && ro != base_hwnd && Some(ro) != owner_opt && IsWindow(Some(ro)).as_bool() {
                Some(ro)
            } else {
                None
            }
        };

        let mut target_hwnd = base_hwnd;
        if base_cls == "TApplication" {
            // Restore TApplication itself first (sends SC_RESTORE so Delphi calls Application.Restore)
            restore_iconic_or_hidden_hwnd(base_hwnd);
            if let Some(main_form) = find_delphi_owned_main_form(base_hwnd) {
                restore_iconic_or_hidden_hwnd(main_form);
                target_hwnd = main_form;
            }
        } else {
            if let Some(own) = owner_opt {
                if IsIconic(own).as_bool() || get_window_class(own) == "TApplication" {
                    restore_iconic_or_hidden_hwnd(own);
                }
            }
            if let Some(ro) = root_owner_opt {
                if IsIconic(ro).as_bool() || get_window_class(ro) == "TApplication" {
                    restore_iconic_or_hidden_hwnd(ro);
                }
            }
        }

        let popup = GetLastActivePopup(target_hwnd);
        let hwnd = if !popup.0.is_null()
            && popup != target_hwnd
            && !IsIconic(target_hwnd).as_bool()
            && IsWindow(Some(popup)).as_bool()
            && IsWindowVisible(popup).as_bool()
        {
            popup
        } else {
            target_hwnd
        };

        // A hidden/minimized window carrying WS_EX_TOPMOST is almost always a stale flag
        // left by a transient activation or an interrupted cockpit mount. Clearing it before
        // restoring/activating keeps the app in the normal band so the topmost Dock stays
        // above it once it becomes visible again.
        clear_stale_hidden_topmost(hwnd);

        // Only the legacy tray path intentionally shows a hidden main window.
        if !allow_hidden && !IsWindowVisible(hwnd).as_bool() {
            return true;
        }
        restore_iconic_or_hidden_hwnd(hwnd);

        let _ = AllowSetForegroundWindow(ASFW_ANY);
        let fg = GetForegroundWindow();
        let cur_tid = GetCurrentThreadId();
        let fg_tid = if !fg.0.is_null() {
            GetWindowThreadProcessId(fg, None)
        } else {
            0
        };
        let target_tid = GetWindowThreadProcessId(hwnd, None);

        let fg_hung = !fg.0.is_null() && IsHungAppWindow(fg).as_bool();
        let target_hung = IsHungAppWindow(hwnd).as_bool();
        let att_fg = !fg_hung
            && fg_tid != 0
            && fg_tid != cur_tid
            && AttachThreadInput(cur_tid, fg_tid, true).as_bool();
        let att_tgt = !target_hung
            && target_tid != 0
            && target_tid != cur_tid
            && target_tid != fg_tid
            && AttachThreadInput(cur_tid, target_tid, true).as_bool();

        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);

        // Restoration was requested exactly once above. SwitchToThisWindow (or a second
        // SW_RESTORE after an async restore) can unmaximize the window again. Foreground
        // retries must only change Z-order, never the saved window placement.
        // Non-blocking Z-order raise for stubborn Chromium/WebView2/multi-window apps.
        if GetForegroundWindow() != hwnd && !IsIconic(hwnd).as_bool() {
            let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
            let was_topmost = (ex & WS_EX_TOPMOST.0) != 0;
            if !was_topmost {
                // Remember that this topmost flag is only our short-lived activation aid.
                // Stage snapshots made during this window must not persist it as if the
                // application itself were an always-on-top window.
                set_transient_topmost(hwnd_id, true);
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_ASYNCWINDOWPOS,
                );
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_NOTOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_ASYNCWINDOWPOS,
                );
                // The async NOTOPMOST above can be dropped or delayed behind a busy/hung
                // target queue, leaving a transiently promoted app permanently topmost over
                // the Stage Wall. Confirm and clear it from a background thread (never the
                // caller/UI thread); skip windows that a cockpit has since mounted as real.
                let cleanup_hwnd = hwnd_id;
                let cleanup_pid = window_process_id(hwnd_id);
                let spawned = std::thread::Builder::new()
                    .name("macdesk-topmost-clear".into())
                    .spawn(move || {
                        std::thread::sleep(std::time::Duration::from_millis(240));
                        if stage_window_has_confined_slot(cleanup_hwnd)
                            || !window_belongs_to_process(cleanup_hwnd, cleanup_pid)
                        {
                            set_transient_topmost(cleanup_hwnd, false);
                            return;
                        }
                        let h = hwnd_from_isize(cleanup_hwnd);
                        if IsWindow(Some(h)).as_bool() && window_has_topmost(h) {
                            let _ = SetWindowPos(
                                h,
                                Some(HWND_NOTOPMOST),
                                0,
                                0,
                                0,
                                0,
                                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                            );
                        }
                        set_transient_topmost(cleanup_hwnd, false);
                    });
                if spawned.is_err() {
                    set_transient_topmost(hwnd_id, false);
                }
            } else {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_TOP),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_ASYNCWINDOWPOS,
                );
            }
            let _ = BringWindowToTop(hwnd);
            let _ = SetForegroundWindow(hwnd);
        }

        if att_tgt {
            let _ = AttachThreadInput(cur_tid, target_tid, false);
        }
        if att_fg {
            let _ = AttachThreadInput(cur_tid, fg_tid, false);
        }

        let still_iconic = IsIconic(hwnd).as_bool() || IsIconic(base_hwnd).as_bool();
        if still_iconic && !is_current_process_elevated() && is_hwnd_elevated(base_hwnd) {
            return false;
        }
        true
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FocusResult {
    Requested,
    Blocked,
    Unavailable,
}

pub fn focus_window_async(hwnd_id: isize, on_done: impl FnOnce(FocusResult) + Send + 'static) {
    focus_window_on_monitor_async(hwnd_id, None, on_done);
}

/// Capture the owner before queueing. The worker serializes the move and the
/// foreground request, then runs the callback without holding the focus lock.
pub fn focus_window_on_monitor_async(
    hwnd_id: isize,
    monitor: Option<ScreenRect>,
    on_done: impl FnOnce(FocusResult) + Send + 'static,
) {
    type Request = (
        isize,
        u32,
        Option<ScreenRect>,
        Box<dyn FnOnce(FocusResult) + Send>,
    );
    let pid = window_process_id(hwnd_id);
    static QUEUE: OnceLock<std::sync::mpsc::Sender<Request>> = OnceLock::new();
    let queue = QUEUE.get_or_init(|| {
        let (tx, rx) = std::sync::mpsc::channel::<Request>();
        std::thread::Builder::new()
            .name("macdesk-focus".into())
            .spawn(move || {
                for (hwnd, pid, monitor, done) in rx {
                    let result = focus_live_app_window(hwnd, pid, monitor);
                    if result.is_none()
                        && window_belongs_to_process(hwnd, pid)
                        && !unsafe { IsWindowVisible(hwnd_from_isize(hwnd)).as_bool() }
                    {
                        // The hotkey may have hidden the client while this request waited.
                        let path = query_exe_path(pid);
                        if tray_chat_group_for_exe_path(&path).is_some() {
                            crate::launch::launch_async_on_monitor(
                                crate::launch::LaunchMode::WakeOrLaunch,
                                &path,
                                "",
                                monitor,
                                |_| {},
                            );
                        }
                    }
                    done(match result {
                        Some(true) => FocusResult::Requested,
                        Some(false) => FocusResult::Blocked,
                        None => FocusResult::Unavailable,
                    });
                }
            })
            .expect("start Dock focus worker");
        tx
    });
    queue
        .send((hwnd_id, pid, monitor, Box::new(on_done)))
        .expect("Dock focus worker exited");
}

pub fn minimize_window(hwnd_id: isize) {
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = ShowWindowAsync(hwnd, SW_MINIMIZE);
        }
    }
}

pub fn close_window(hwnd_id: isize) {
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = PostMessageW(Some(hwnd), WM_CLOSE, WPARAM(0), LPARAM(0));
        }
    }
}

/// Allocation-free compare of a Windows class name (ASCII) against a UTF-16 buffer.
///
/// The old code built a `String` for every top-level window on every scan; a full Z-order scan is
/// ~395 windows and measured 0.063 ms with the allocation vs 0.037 ms without.
fn class_name_eq(buf: &[u16], name: &str) -> bool {
    buf.len() == name.len() && buf.iter().zip(name.bytes()).all(|(c, b)| *c == b as u16)
}

/// `Progman` / `WorkerW` — the shell's wallpaper hosts.
fn is_desktop_host_window(hwnd: HWND) -> bool {
    let mut buf = [0u16; 32];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    len > 0 && (class_name_eq(&buf[..len], "Progman") || class_name_eq(&buf[..len], "WorkerW"))
}

/// One top-level window in a front-to-back Z-order snapshot (`index 0` = frontmost).
///
/// Every decision this module makes about the desktop layer is a pure function of this list, which
/// is what makes the rules testable without a live desktop — issue #19 and its "小组件浮于顶部"
/// follow-up both came from exactly these transitions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ZWindow {
    pub hwnd: isize,
    pub visible: bool,
    pub topmost: bool,
    pub is_host: bool,
    pub is_macdesk: bool,
}

/// How far the layer probe walks down before giving up; only a broken Z-order pays the full budget.
const LAYER_WALK_STEPS: usize = 64;
/// How far the placement probe walks up past topmost windows.
const ABOVE_ANCHOR_HOPS: usize = 16;

/// Front-to-back snapshot of every top-level window.
///
/// One pass per reconcile tick: the old code re-scanned the whole desktop once per widget *and* once
/// per layer check, i.e. ~2 × 7 full walks of ~550 windows every 120 ms on a seven-widget desktop.
pub fn desktop_z_order() -> Vec<ZWindow> {
    let mut out = Vec::with_capacity(640);
    unsafe {
        let Ok(mut cur) = GetTopWindow(None) else {
            return out;
        };
        while !cur.0.is_null() {
            let ex = GetWindowLongPtrW(cur, GWL_EXSTYLE) as u32;
            out.push(ZWindow {
                hwnd: cur.0 as isize,
                visible: IsWindowVisible(cur).as_bool(),
                topmost: (ex & WS_EX_TOPMOST.0) != 0,
                is_host: is_desktop_host_window(cur),
                is_macdesk: is_macdesk_window(cur),
            });
            // End of the Z-order (and any API failure) simply ends the scan.
            match GetWindow(cur, GW_HWNDNEXT) {
                Ok(next) => cur = next,
                Err(_) => break,
            }
        }
    }
    out
}

/// Index of the TOP-most visible desktop host — the anchor that defines the desktop layer.
///
/// The anchor must be the *highest* host, not the lowest: placement lands a window directly above
/// the anchor, and with several `WorkerW` windows stacked above `Progman`, "above the lowest host"
/// is still *underneath* the others — i.e. painted over by the wallpaper (measured: widget stuck
/// between two hosts, 0.04 % of the scan tripped on it). Above the highest host, however, there is
/// nothing but real app windows on a live desktop.
fn anchor_index(zs: &[ZWindow]) -> Option<usize> {
    zs.iter().position(|w| w.visible && w.is_host)
}

/// True when the window at `idx` sits in the desktop layer: above a wallpaper host with no
/// *foreign* visible window in between.
///
/// Checking `WS_EX_TOPMOST` alone is not enough: a window can be non-topmost yet sit at the TOP of
/// the normal band (DComp surface rebuild, `BringWindowToTop`, `show()`) where it covers every
/// application. Sibling MacDesk windows (other widgets, the Dock, the menu bar) do not count as
/// foreign — they live in the same layer.
fn in_desktop_layer(zs: &[ZWindow], idx: usize) -> bool {
    for w in zs.iter().skip(idx + 1).take(LAYER_WALK_STEPS) {
        if w.is_host {
            return true;
        }
        if w.visible && !w.is_macdesk {
            return false;
        }
    }
    false
}

/// True when a visible application window sits BELOW the window at `idx` — i.e. it is being covered.
///
/// This is the half of the invariant that does not depend on a wallpaper host existing, so it also
/// guards the no-host fallback (Explorer restarting, third-party wallpaper tools owning the desk).
fn covers_an_app(zs: &[ZWindow], idx: usize) -> bool {
    zs.iter()
        .skip(idx + 1)
        .any(|w| w.visible && !w.is_host && !w.is_macdesk && !w.topmost)
}

/// The window to insert after so the widget lands directly above the anchor: the lowest non-topmost
/// window above it. `None` means nothing lives above the anchor, so the `HWND_NOTOPMOST` landing
/// spot is already the layer.
fn insert_after_index(zs: &[ZWindow], anchor: usize) -> Option<usize> {
    let mut i = anchor;
    for _ in 0..ABOVE_ANCHOR_HOPS {
        i = i.checked_sub(1)?;
        if !zs[i].topmost {
            return Some(i);
        }
    }
    None
}

/// Lowest visible foreign window — the placement reference when the shell exposes no visible
/// wallpaper host at all. `None` = no application is on screen.
fn lowest_app_index(zs: &[ZWindow]) -> Option<usize> {
    zs.iter()
        .rposition(|w| w.visible && !w.is_host && !w.is_macdesk && !w.topmost)
}

/// True when the window at `idx` is where a desktop-layer widget belongs: not topmost, not covering
/// an application, and — when the shell exposes a host — sitting above its wallpaper.
fn layer_ok(zs: &[ZWindow], idx: usize, anchor: Option<usize>) -> bool {
    !zs[idx].topmost
        && !covers_an_app(zs, idx)
        && (anchor.is_none() || in_desktop_layer(zs, idx))
}

/// True when `hwnd` belongs to MacDesk (class `MacDesk*`) — i.e. it is a desktop-layer sibling.
fn is_macdesk_window(hwnd: HWND) -> bool {
    const PREFIX: &[u8] = b"MacDesk";
    let mut buf = [0u16; 64];
    let len = unsafe { GetClassNameW(hwnd, &mut buf) } as usize;
    len >= PREFIX.len()
        && buf[..PREFIX.len()]
            .iter()
            .zip(PREFIX.iter())
            .all(|(c, b)| *c == *b as u16)
}

/// True when `hwnd_id` currently sits in the desktop layer: somewhere above a wallpaper host, with
/// no *foreign* visible window between it and that host.
///
/// This is the Z-order half of the reconciler, and it is essential: checking `WS_EX_TOPMOST` alone
/// is not enough. A window can be non-topmost yet sit at the TOP of the normal band — after a DComp
/// surface rebuild, a `BringWindowToTop`, or `show()` — where it covers every application window
/// and a topmost-only probe would never correct it (issue #19 follow-up: "小组件偶尔还会跑到最前
/// 端").
///
/// Sibling MacDesk windows (widgets stacked on each other, the Dock, the menu bar) do NOT count as
/// a foreign window: they live in the same layer and are expected to be between widgets and host.
pub fn widget_in_desktop_layer(hwnd_id: isize) -> bool {
    let zs = desktop_z_order();
    let Some(idx) = zs.iter().position(|w| w.hwnd == hwnd_id) else {
        return false;
    };
    anchor_index(&zs).is_some() && in_desktop_layer(&zs, idx)
}

/// True when a visible desktop host currently sits ABOVE `hwnd_id`, i.e. the wallpaper is covering
/// the window right now.
///
/// Used as a contradiction check by the reconciler: "the desktop is not being shown" and "a host
/// covers this widget" cannot both be true, and the wrong half of that pair is the one that leaves
/// an invisible widget behind. Visibility wins — the caller re-pins instead of leaving it buried.
/// Directly above a widget there is normally nothing but sibling widgets and topmost windows, so
/// this check is a single pass over the windows that precede it in the snapshot.
pub fn widget_below_desktop_host(hwnd_id: isize) -> bool {
    let zs = desktop_z_order();
    let Some(idx) = zs.iter().position(|w| w.hwnd == hwnd_id) else {
        return false;
    };
    zs[..idx].iter().any(|w| w.visible && w.is_host)
}

/// Move `hwnd` into the desktop layer using a snapshot that was taken by the caller.
///
/// 1. `HWND_NOTOPMOST` — leave the topmost band explicitly. `SetWindowPos(w, <normal window>)` never
///    clears `WS_EX_TOPMOST`, so any placement that starts from a topmost window stays in the band,
///    i.e. over every app window.
/// 2. Insert after the lowest non-topmost window above the anchor. `SetWindowPos(w, H)` puts `w`
///    **below** `H`; from the normal band that lands it just above the host.
///
/// With no visible host (Explorer restarting, third-party wallpaper tools) it inserts below the
/// lowest application window instead, so a widget still never covers an app — the old code simply
/// gave up and left the widget wherever it was.
fn place_in_desktop_layer(hwnd: HWND, zs: &[ZWindow]) -> bool {
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
    unsafe {
        if SetWindowPos(hwnd, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags).is_err() {
            return false;
        }
        let target = match anchor_index(zs) {
            Some(a) => insert_after_index(zs, a),
            None => lowest_app_index(zs),
        };
        match target {
            None => true,
            Some(i) => SetWindowPos(hwnd, Some(hwnd_from_isize(zs[i].hwnd)), 0, 0, 0, 0, flags)
                .is_ok(),
        }
    }
}

/// Outcome of one desktop-layer reconcile pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct WidgetLayerReport {
    pub checked: u32,
    pub moved: u32,
    pub failed: u32,
}

/// Reconcile every visible widget window in ONE Z-order pass.
///
/// Same rules as [`set_widget_topmost`], but the snapshot is taken once per tick instead of once per
/// widget and once per layer check, and it is re-taken only when something actually moved (a
/// `SetWindowPos` can succeed and still leave the window in the wrong band, and a move shifts the
/// indices of everything below it).
pub fn place_widgets_in_desktop_layer(hwnd_ids: &[isize]) -> WidgetLayerReport {
    let mut report = WidgetLayerReport::default();
    if hwnd_ids.is_empty() {
        return report;
    }
    let zs = desktop_z_order();
    let anchor = anchor_index(&zs);
    let mut moved: Vec<isize> = Vec::new();
    for &id in hwnd_ids {
        report.checked += 1;
        let Some(idx) = zs.iter().position(|w| w.hwnd == id) else {
            continue;
        };
        if layer_ok(&zs, idx, anchor) {
            continue;
        }
        if place_in_desktop_layer(hwnd_from_isize(id), &zs) {
            report.moved += 1;
            moved.push(id);
        } else {
            report.failed += 1;
        }
    }
    if !moved.is_empty() {
        let after = desktop_z_order();
        let anchor_after = anchor_index(&after);
        for id in moved {
            let Some(idx) = after.iter().position(|w| w.hwnd == id) else {
                report.failed += 1;
                continue;
            };
            if !layer_ok(&after, idx, anchor_after) {
                report.failed += 1;
            }
        }
    }
    report
}

/// Put a widget in the topmost band (`topmost = true`) or back into the desktop layer.
///
/// The desktop layer is **directly above the highest wallpaper host** — not `HWND_BOTTOM`, which is
/// the absolute bottom of the Z-order (under `Progman`, painted over by the wallpaper).
///
/// The `topmost = false` path re-checks the Z-order instead of trusting the `WS_EX_TOPMOST` flag. A
/// window can lose its topmost bit yet end up at the top of the normal band (surface rebuild,
/// `BringWindowToTop`, `show()`); flag-only probes then report "already correct" forever and the
/// widget stays in front of every application — issue #19 follow-up: "小组件偶尔还会跑到最前端".
///
/// Prefer [`place_widgets_in_desktop_layer`] when several widgets are reconciled in one tick: it
/// shares a single snapshot instead of scanning the desktop once per widget.
pub fn set_widget_topmost(hwnd_id: isize, topmost: bool) -> bool {
    let hwnd = hwnd_from_isize(hwnd_id);
    if !unsafe { IsWindow(Some(hwnd)) }.as_bool() {
        return false;
    }
    let zs = desktop_z_order();
    let Some(idx) = zs.iter().position(|w| w.hwnd == hwnd_id) else {
        return false;
    };
    let anchor = anchor_index(&zs);
    let is_top = zs[idx].topmost;
    if topmost {
        if is_top {
            return true;
        }
        return unsafe {
            SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            )
        }
        .is_ok();
    }
    if layer_ok(&zs, idx, anchor) {
        return true;
    }
    place_in_desktop_layer(hwnd, &zs) && widget_in_desktop_layer(hwnd_id)
}

/// Table-driven coverage for the desktop-layer rules.
///
/// These transitions are not observable in a headless test, so the decision logic is kept pure over
/// [`ZWindow`] slices and pinned down here. Both "小组件浮在我的窗口上面" reports (issue #19 and its
/// follow-up) came from exactly these steps, so every case below is a scene that was measured live.
#[cfg(test)]
mod desktop_layer_tests {
    use super::*;

    fn host(hwnd: isize) -> ZWindow {
        ZWindow {
            hwnd,
            visible: true,
            topmost: false,
            is_host: true,
            is_macdesk: false,
        }
    }

    fn app(hwnd: isize) -> ZWindow {
        ZWindow {
            hwnd,
            visible: true,
            topmost: false,
            is_host: false,
            is_macdesk: false,
        }
    }

    fn hidden_app(hwnd: isize) -> ZWindow {
        ZWindow {
            hwnd,
            visible: false,
            ..app(hwnd)
        }
    }

    fn widget(hwnd: isize, topmost: bool) -> ZWindow {
        ZWindow {
            hwnd,
            visible: true,
            topmost,
            is_host: false,
            is_macdesk: true,
        }
    }

    #[test]
    fn widget_just_above_the_host_is_healthy() {
        let zs = vec![app(10), widget(20, false), host(90)];
        let anchor = anchor_index(&zs);
        assert_eq!(anchor, Some(2));
        assert!(in_desktop_layer(&zs, 1));
        assert!(!covers_an_app(&zs, 1));
        assert!(layer_ok(&zs, 1, anchor));
    }

    /// The sampled live state behind the "小组件还有时候会浮于顶部" screenshot: a widget parked in the
    /// topmost band above every app window, sibling topmost surfaces (Dock / menu bar) around it.
    #[test]
    fn widget_parked_in_the_topmost_band_is_never_healthy() {
        let zs = vec![widget(1, true), app(10), host(90)];
        let anchor = anchor_index(&zs);
        assert!(!layer_ok(&zs, 0, anchor));
        // The repair lands it directly above the host, i.e. after the app window.
        assert_eq!(insert_after_index(&zs, anchor.unwrap()), Some(1));
    }

    /// A widget that lost the topmost bit but sits at the top of the normal band still covers apps.
    #[test]
    fn non_topmost_widget_over_an_app_is_still_broken() {
        let zs = vec![widget(20, false), app(10), host(90)];
        assert!(covers_an_app(&zs, 0));
        assert!(!layer_ok(&zs, 0, anchor_index(&zs)));
    }

    /// Topmost siblings above the anchor must never be used as an insert target: inserting after a
    /// topmost window re-promotes the widget into the band (measured).
    #[test]
    fn placement_skips_topmost_windows_above_the_anchor() {
        let zs = vec![
            widget(1, true),
            widget(2, true),
            app(10),
            app(11),
            host(90),
        ];
        assert_eq!(insert_after_index(&zs, 4), Some(3));
    }

    /// Nothing lives above the anchor: `HWND_NOTOPMOST` already lands in the desktop layer.
    #[test]
    fn nothing_above_the_anchor_needs_no_second_move() {
        let zs = vec![host(90), app(10), widget(20, false)];
        assert_eq!(anchor_index(&zs), Some(0));
        assert_eq!(insert_after_index(&zs, 0), None);
    }

    /// Win+D raises the host above the widgets: buried, so the reconciler must re-pin.
    #[test]
    fn host_raised_over_the_widget_requires_a_repair() {
        let zs = vec![host(90), app(10), widget(20, false)];
        assert!(!in_desktop_layer(&zs, 2));
        assert!(!layer_ok(&zs, 2, anchor_index(&zs)));
    }

    /// No visible host at all (Explorer restarting, third-party wallpaper tool): the lowest app
    /// window is the placement reference — the widget still never covers an application.
    #[test]
    fn without_a_visible_host_the_lowest_app_is_the_reference() {
        let zs = vec![app(10), app(11), widget(20, true)];
        assert_eq!(anchor_index(&zs), None);
        assert_eq!(lowest_app_index(&zs), Some(1));
        assert!(!layer_ok(&zs, 2, None));

        let below_everything = vec![app(10), app(11), widget(20, false)];
        assert!(layer_ok(&below_everything, 2, None));
    }

    #[test]
    fn hidden_windows_do_not_break_the_layer() {
        let zs = vec![widget(20, false), hidden_app(30), host(90)];
        assert!(in_desktop_layer(&zs, 0));
    }

    #[test]
    fn the_layer_walk_gives_up_after_the_step_budget() {
        let mut zs = vec![widget(20, false)];
        zs.extend((0..LAYER_WALK_STEPS).map(|i| hidden_app(1000 + i as isize)));
        zs.push(host(90));
        assert!(!in_desktop_layer(&zs, 0));
    }

    #[test]
    fn the_anchor_is_the_top_most_visible_host() {
        let stacked = vec![app(10), host(90), host(91), host(92)];
        assert_eq!(anchor_index(&stacked), Some(1));

        let hidden_top = vec![
            app(10),
            ZWindow {
                visible: false,
                ..host(90)
            },
            host(91),
        ];
        assert_eq!(anchor_index(&hidden_top), Some(2));
    }
}

pub fn toggle_pin_top(hwnd_id: isize) -> bool {
    unsafe {
        let hwnd = if hwnd_id != 0 {
            hwnd_from_isize(hwnd_id)
        } else {
            GetForegroundWindow()
        };
        if !IsWindow(Some(hwnd)).as_bool() {
            return false;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        let currently_top = (ex & WS_EX_TOPMOST.0) != 0;
        let after = if currently_top {
            HWND_NOTOPMOST
        } else {
            HWND_TOPMOST
        };
        let _ = SetWindowPos(
            hwnd,
            Some(after),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        !currently_top
    }
}

pub fn position_window_rect(hwnd_id: isize, target: ScreenRect) {
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if !IsWindow(Some(hwnd)).as_bool() || IsHungAppWindow(hwnd).as_bool() {
            return;
        }
        if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() {
            let _ = ShowWindow(hwnd, SW_RESTORE);
        }
        // Compensate DWM invisible shadow borders for pixel-flush snapping
        let mut raw = RECT::default();
        let mut ext = RECT::default();
        let (dl, dt, dr, db) = if GetWindowRect(hwnd, &mut raw).is_ok()
            && DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut ext as *mut RECT as *mut _,
                std::mem::size_of::<RECT>() as u32,
            )
            .is_ok()
        {
            (
                ext.left - raw.left,
                ext.top - raw.top,
                raw.right - ext.right,
                raw.bottom - ext.bottom,
            )
        } else {
            (0, 0, 0, 0)
        };
        let x = target.left - dl;
        let y = target.top - dt;
        let w = (target.width() + dl + dr).max(160);
        let h = (target.height() + dt + db).max(120);
        let _ = SetWindowPos(hwnd, None, x, y, w, h, SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS);
    }
}

pub fn snap_foreground_window(layout: SnapLayout) {
    let hwnd = unsafe { GetForegroundWindow() };
    let hid = hwnd_to_isize(hwnd);
    if hid == 0 {
        return;
    }
    let (_, wa) = get_primary_monitor_rects();
    let w = wa.width();
    let h = wa.height();
    let rect = match layout {
        SnapLayout::Left => ScreenRect {
            left: wa.left,
            top: wa.top,
            right: wa.left + w / 2,
            bottom: wa.bottom,
        },
        SnapLayout::Right => ScreenRect {
            left: wa.left + w / 2,
            top: wa.top,
            right: wa.right,
            bottom: wa.bottom,
        },
        SnapLayout::Top => ScreenRect {
            left: wa.left,
            top: wa.top,
            right: wa.right,
            bottom: wa.top + h / 2,
        },
        SnapLayout::Bottom => ScreenRect {
            left: wa.left,
            top: wa.top + h / 2,
            right: wa.right,
            bottom: wa.bottom,
        },
        SnapLayout::Center => {
            let cw = ((w as f32) * 0.72).round() as i32;
            let ch = ((h as f32) * 0.78).round() as i32;
            let cx = wa.left + (w - cw) / 2;
            let cy = wa.top + (h - ch) / 2;
            ScreenRect {
                left: cx,
                top: cy,
                right: cx + cw,
                bottom: cy + ch,
            }
        }
        SnapLayout::Maximize => {
            unsafe {
                let _ = ShowWindow(hwnd, SW_MAXIMIZE);
            }
            return;
        }
    };
    position_window_rect(hid, rect);
}

pub fn get_taskbar_auto_hide() -> bool {
    unsafe {
        let cls = to_wide("Shell_TrayWnd");
        if let Ok(hwnd) = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null()) {
            let mut abd = APPBARDATA {
                cbSize: std::mem::size_of::<APPBARDATA>() as u32,
                hWnd: hwnd,
                ..Default::default()
            };
            let state = SHAppBarMessage(ABM_GETSTATE, &mut abd);
            return (state & ABS_AUTOHIDE as usize) != 0;
        }
    }
    false
}

pub(crate) unsafe fn set_taskbar_hwnd_visible(hwnd: HWND, show: bool) {
    unsafe {
        if hwnd.0.is_null() {
            return;
        }
        if show {
            // bRedraw = true + SWP_FRAMECHANGED + RedrawWindow ensures Win11 XAML taskbar
            // immediately repaints cleanly instead of staying invisible after restoring region!
            let _ = SetWindowRgn(hwnd, None, true);
            let _ = ShowWindowAsync(hwnd, SW_SHOW);
            let _ = SetWindowPos(
                hwnd,
                None,
                0,
                0,
                0,
                0,
                SWP_NOMOVE
                    | SWP_NOSIZE
                    | SWP_NOZORDER
                    | SWP_NOACTIVATE
                    | SWP_SHOWWINDOW
                    | SWP_FRAMECHANGED,
            );
            let _ = RedrawWindow(
                Some(hwnd),
                None,
                None,
                RDW_INVALIDATE | RDW_ERASE | RDW_FRAME | RDW_ALLCHILDREN,
            );
        } else {
            let rgn = CreateRectRgn(0, 0, 0, 0);
            if !rgn.is_invalid() {
                // Ownership of rgn transfers to Windows on success; free it on failure so no GDI leak!
                if SetWindowRgn(hwnd, Some(rgn), false) == 0 {
                    let _ = DeleteObject(rgn.into());
                }
            }
            let _ = ShowWindowAsync(hwnd, SW_HIDE);
        }
    }
}

fn toggle_start_buttons(show: bool) {
    unsafe {
        let btn_cls = to_wide("Button");
        for title in ["Start", "开始"] {
            let t = to_wide(title);
            if let Ok(h) = FindWindowW(PCWSTR(btn_cls.as_ptr()), PCWSTR(t.as_ptr())) {
                if !h.0.is_null() {
                    set_taskbar_hwnd_visible(h, show);
                }
            }
        }
    }
}

/// Fast periodic enforcement when `taskbar.mode == "hidden"` so Win10 Explorer can NEVER
/// resurface the 2px bottom trigger line or slide the taskbar back up when hovering the Dock.
/// Returns `true` if Explorer had resurfaced a taskbar window and we re-hid it.
pub fn ensure_taskbar_hidden() -> bool {
    let mut rehid = false;
    unsafe {
        let cls = to_wide("Shell_TrayWnd");
        if let Ok(hwnd) = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null()) {
            if !hwnd.0.is_null() && IsWindowVisible(hwnd).as_bool() {
                set_taskbar_hwnd_visible(hwnd, false);
                rehid = true;
            }
        }
        toggle_start_buttons(false);
    }
    rehid
}

static TASKBAR_CLIPPED_HIDDEN: AtomicBool = AtomicBool::new(false);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskbarAutoHideAction {
    LeaveUnchanged,
    EnableIfOff,
    ResyncEnabled,
    DisableIfOn,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TaskbarTransitionPlan {
    pub guard_hidden: bool,
    pub hide_windows: bool,
    pub restore_windows: bool,
    pub autohide_action: TaskbarAutoHideAction,
}

/// Pure decision function for Windows taskbar mode transitions (Issue #8):
/// 1) Never clears the user's Windows Settings auto-hide flag unless `explicit_disable_autohide` is true.
/// 2) Never runs `SetWindowRgn` / `SW_SHOW` on a healthy native/auto-hide taskbar unless MacDesk
///    actually hid it (`was_clipped_hidden`), avoiding Explorer state-machine desyncs.
/// 3) Whenever visibility/region IS restored while OS auto-hide is active, resyncs Explorer via
///    `ABM_SETSTATE(0) -> ABM_SETSTATE(ABS_AUTOHIDE)` so auto-retract keeps working without restarting explorer.exe.
pub fn plan_taskbar_transition(
    mode: &str,
    was_clipped_hidden: bool,
    os_autohide_now: bool,
    explicit_disable_autohide: bool,
) -> TaskbarTransitionPlan {
    match mode {
        "hidden" => TaskbarTransitionPlan {
            guard_hidden: true,
            hide_windows: true,
            restore_windows: false,
            autohide_action: TaskbarAutoHideAction::LeaveUnchanged,
        },
        "autohide" => {
            let autohide_action = if was_clipped_hidden && os_autohide_now {
                TaskbarAutoHideAction::ResyncEnabled
            } else if !os_autohide_now {
                TaskbarAutoHideAction::EnableIfOff
            } else {
                TaskbarAutoHideAction::LeaveUnchanged
            };
            TaskbarTransitionPlan {
                guard_hidden: false,
                hide_windows: false,
                restore_windows: was_clipped_hidden,
                autohide_action,
            }
        }
        _ => {
            let autohide_action = if explicit_disable_autohide {
                if os_autohide_now {
                    TaskbarAutoHideAction::DisableIfOn
                } else {
                    TaskbarAutoHideAction::LeaveUnchanged
                }
            } else if was_clipped_hidden && os_autohide_now {
                TaskbarAutoHideAction::ResyncEnabled
            } else {
                TaskbarAutoHideAction::LeaveUnchanged
            };
            TaskbarTransitionPlan {
                guard_hidden: false,
                hide_windows: false,
                restore_windows: was_clipped_hidden,
                autohide_action,
            }
        }
    }
}

unsafe fn set_explorer_autohide_state(hwnd: HWND, enabled: bool) {
    unsafe {
        let mut abd = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: hwnd,
            lParam: LPARAM(if enabled { ABS_AUTOHIDE as isize } else { 0 }),
            ..Default::default()
        };
        SHAppBarMessage(ABM_SETSTATE, &mut abd);
    }
}

pub fn set_taskbar_mode(mode: &str) {
    // Default caller semantics: preserve OS auto-hide unless explicitly clearing it via
    // `set_taskbar_mode_explicit(mode, true)`.
    set_taskbar_mode_explicit(mode, false);
}

fn window_region_is_empty(hwnd: HWND) -> bool {
    unsafe {
        let region = CreateRectRgn(0, 0, 0, 0);
        if region.is_invalid() {
            return false;
        }
        let empty = GetWindowRgn(hwnd, region) == NULLREGION;
        let _ = DeleteObject(region.into());
        empty
    }
}

pub fn set_taskbar_mode_explicit(mode: &str, explicit_disable_autohide: bool) {
    // CRITICAL on Win11: disable the SetWinEventHook taskbar-hide guard BEFORE showing
    // Shell_TrayWnd so our own hook can NEVER race and re-clip/re-hide the restored taskbar!
    crate::osd_suppress::set_taskbar_guard_hidden(mode == "hidden");
    unsafe {
        let cls = to_wide("Shell_TrayWnd");
        let Ok(hwnd) = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null()) else {
            return;
        };
        if hwnd.0.is_null() {
            return;
        }
        let was_clipped_hidden = mode != "hidden"
            && (TASKBAR_CLIPPED_HIDDEN.load(Ordering::Acquire)
                || !IsWindowVisible(hwnd).as_bool()
                || window_region_is_empty(hwnd));
        let os_autohide_now = get_taskbar_auto_hide();
        let plan = plan_taskbar_transition(
            mode,
            was_clipped_hidden,
            os_autohide_now,
            explicit_disable_autohide,
        );

        if plan.hide_windows {
            // Clip the primary taskbar without broadcasting a change to Windows auto-hide.
            TASKBAR_CLIPPED_HIDDEN.store(true, Ordering::Release);
            set_taskbar_hwnd_visible(hwnd, false);
            toggle_start_buttons(false);
            return;
        }

        if plan.restore_windows {
            TASKBAR_CLIPPED_HIDDEN.store(false, Ordering::Release);
            set_taskbar_hwnd_visible(hwnd, true);
            toggle_start_buttons(true);
        }

        match plan.autohide_action {
            TaskbarAutoHideAction::LeaveUnchanged => {}
            TaskbarAutoHideAction::EnableIfOff => {
                set_explorer_autohide_state(hwnd, true);
            }
            TaskbarAutoHideAction::ResyncEnabled => {
                // Re-lock Explorer's internal Win10/11 auto-hide state machine after restoring
                // Shell_TrayWnd visibility/region so the taskbar auto-retracts cleanly without
                // ever needing an explorer.exe restart!
                set_explorer_autohide_state(hwnd, false);
                set_explorer_autohide_state(hwnd, true);
            }
            TaskbarAutoHideAction::DisableIfOn => {
                set_explorer_autohide_state(hwnd, false);
            }
        }
    }
}

fn secondary_taskbar_windows() -> impl Iterator<Item = HWND> {
    let cls = to_wide("Shell_SecondaryTrayWnd");
    let mut after = HWND::default();
    std::iter::from_fn(move || {
        let hwnd = unsafe { FindWindowExW(None, Some(after), PCWSTR(cls.as_ptr()), PCWSTR::null()) }.ok()?;
        if hwnd.0.is_null() {
            return None;
        }
        after = hwnd;
        Some(hwnd)
    })
}

/// Updates only taskbars on non-primary monitors and leaves the native auto-hide setting alone.
pub fn set_secondary_taskbars_hidden(hidden: bool) {
    let was_hidden = crate::osd_suppress::set_secondary_taskbar_guard_hidden(hidden);
    for hwnd in secondary_taskbar_windows() {
        let visible = unsafe { IsWindowVisible(hwnd) }.as_bool();
        let clipped = window_region_is_empty(hwnd);
        if hidden && visible && !clipped {
            unsafe { set_taskbar_hwnd_visible(hwnd, false) };
        } else if !hidden && (clipped || (was_hidden && !visible)) {
            unsafe { set_taskbar_hwnd_visible(hwnd, true) };
        }
    }
}

pub fn register_appbar(hwnd_id: isize, top: bool, thickness: i32) {
    let (mon, _) = get_primary_monitor_rects();
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        // Remove any prior registration for this HWND first so thickness/edge updates ALWAYS succeed cleanly!
        let mut rem = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: hwnd,
            ..Default::default()
        };
        SHAppBarMessage(ABM_REMOVE, &mut rem);

        let mut abd = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: hwnd,
            uEdge: if top { ABE_TOP } else { ABE_BOTTOM },
            rc: if top {
                RECT {
                    left: mon.left,
                    top: mon.top,
                    right: mon.right,
                    bottom: mon.top + thickness,
                }
            } else {
                RECT {
                    left: mon.left,
                    top: mon.bottom - thickness,
                    right: mon.right,
                    bottom: mon.bottom,
                }
            },
            ..Default::default()
        };
        SHAppBarMessage(ABM_NEW, &mut abd);
        SHAppBarMessage(ABM_QUERYPOS, &mut abd);
        if top {
            abd.rc.bottom = abd.rc.top + thickness;
        } else {
            abd.rc.top = abd.rc.bottom - thickness;
        }
        SHAppBarMessage(ABM_SETPOS, &mut abd);
    }
}

/// Refits any currently-maximized desktop windows that are still sitting underneath our top MenuBar
/// or bottom Dock (e.g. apps maximized before MacDesk started, or custom-chrome WebView2/Electron windows).
/// Uses non-blocking `ShowWindowAsync` so a slow/hung third-party app can NEVER stall MacDesk!
pub fn refit_maximized_windows_to_work_area(own_hwnds: &HashSet<isize>, compatibility: &macdesk_core::config::CompatibilityConfig) {
    static REFIT_IN_FLIGHT: AtomicBool = AtomicBool::new(false);
    if REFIT_IN_FLIGHT.load(Ordering::Acquire) {
        return;
    }
    let (_, wa) = get_primary_monitor_rects();
    let primary_hmon =
        unsafe { MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY).0 as isize };
    struct Ctx<'a> {
        own: &'a HashSet<isize>,
        compatibility: &'a macdesk_core::config::CompatibilityConfig,
        self_pid: u32,
        primary_hmon: isize,
        wa: ScreenRect,
        targets: Vec<isize>,
    }
    unsafe extern "system" fn proc(hwnd: HWND, lparam: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lparam.0 as *mut Ctx);
            let hid = hwnd_to_isize(hwnd);
            if ctx.own.contains(&hid)
                || !IsWindowVisible(hwnd).as_bool()
                || !IsZoomed(hwnd).as_bool()
                || IsHungAppWindow(hwnd).as_bool()
            {
                return BOOL(1);
            }
            // NEVER restore/flicker maximized windows living on secondary monitors!
            if MonitorFromWindow(hwnd, MONITOR_DEFAULTTONEAREST).0 as isize != ctx.primary_hmon {
                return BOOL(1);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == ctx.self_pid {
                return BOOL(1);
            }
            if macdesk_core::compatibility::native_compatibility_app(ctx.compatibility, &query_exe_path(pid)) {
                return BOOL(1);
            }
            let mut ext = RECT::default();
            let got = DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut ext as *mut RECT as *mut _,
                std::mem::size_of::<RECT>() as u32,
            )
            .is_ok()
                || GetWindowRect(hwnd, &mut ext).is_ok();
            if got && (ext.top < ctx.wa.top - 4 || ext.bottom > ctx.wa.bottom + 4) {
                ctx.targets.push(hid);
            }
            BOOL(1)
        }
    }
    let mut ctx = Ctx {
        own: own_hwnds,
        compatibility,
        self_pid: unsafe { GetCurrentProcessId() },
        primary_hmon,
        wa,
        targets: Vec::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(proc), LPARAM(&mut ctx as *mut Ctx as isize));
    }
    if ctx.targets.is_empty() || REFIT_IN_FLIGHT.swap(true, Ordering::AcqRel) {
        return;
    }
    let targets = ctx.targets;
    std::thread::spawn(move || unsafe {
        // Stagger refit one window at a time with enough settle time (75ms) + SWP_FRAMECHANGED
        // so Chromium/Edge/Electron multi-process frames ALWAYS recalculate non-client caption
        // button hitboxes (`−` `□` `×`) cleanly instead of desyncing WM_NCHITTEST!
        for &hid in &targets {
            let h = hwnd_from_isize(hid);
            if IsWindow(Some(h)).as_bool() && IsZoomed(h).as_bool() {
                let _ = ShowWindowAsync(h, SW_RESTORE);
                std::thread::sleep(std::time::Duration::from_millis(75));
                if IsWindow(Some(h)).as_bool() {
                    let _ = ShowWindowAsync(h, SW_MAXIMIZE);
                    std::thread::sleep(std::time::Duration::from_millis(35));
                    let _ = SetWindowPos(
                        h,
                        None,
                        0,
                        0,
                        0,
                        0,
                        SWP_NOMOVE
                            | SWP_NOSIZE
                            | SWP_NOZORDER
                            | SWP_NOACTIVATE
                            | SWP_FRAMECHANGED
                            | SWP_ASYNCWINDOWPOS,
                    );
                }
                std::thread::sleep(std::time::Duration::from_millis(24));
            }
        }
        REFIT_IN_FLIGHT.store(false, Ordering::Release);
    });
}

pub fn unregister_appbar(hwnd_id: isize) {
    unsafe {
        let mut abd = APPBARDATA {
            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
            hWnd: hwnd_from_isize(hwnd_id),
            ..Default::default()
        };
        SHAppBarMessage(ABM_REMOVE, &mut abd);
    }
}

/// Directly sets the primary monitor desktop work area via `SPI_SETWORKAREA` (with flags=0 so Win10
/// Explorer's `Shell_TrayWnd` does NOT receive `WM_SETTINGCHANGE` and reset the work area back to 0!).
/// All maximized windows (Win32, Chromium, Electron, Wails/WebView2 apps like Arke) query the updated
/// kernel `rcWork` directly and stay cleanly between the top MenuBar and bottom Dock!
/// Returns `true` if the work area actually changed.
pub fn set_primary_work_area_insets(
    top_px: i32,
    bottom_px: i32,
    preserve_native_taskbar_bottom: bool,
) -> bool {
    let (mon, cur_wa) = get_primary_monitor_rects();
    let target_top = (mon.top + top_px.max(0)).min(mon.bottom - 200);
    let target_bottom = if preserve_native_taskbar_bottom {
        cur_wa.bottom.min(mon.bottom).max(target_top + 200)
    } else {
        (mon.bottom - bottom_px.max(0)).max(target_top + 200)
    };
    if cur_wa.left == mon.left
        && cur_wa.right == mon.right
        && cur_wa.top == target_top
        && cur_wa.bottom == target_bottom
    {
        return false;
    }
    let mut rc = RECT {
        left: mon.left,
        top: target_top,
        right: mon.right,
        bottom: target_bottom,
    };
    let ok = unsafe {
        SystemParametersInfoW(
            SPI_SETWORKAREA,
            0,
            Some(&mut rc as *mut RECT as *mut _),
            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
        )
        .is_ok()
    };
    if ok {
        notify_desktop_work_area_changed();
    }
    ok
}

/// Notifies ONLY the Windows desktop icon host (`Progman` / `SHELLDLL_DefView`) that the work area
/// changed so desktop files naturally reflow below the top 32px MenuBar, WITHOUT broadcasting to
/// `Shell_TrayWnd` (which would reset work area or cause a 300ms desktop-wide freeze!).
pub fn notify_desktop_work_area_changed() {
    unsafe {
        let pm_cls = to_wide("Progman");
        if let Ok(pm) = FindWindowW(PCWSTR(pm_cls.as_ptr()), PCWSTR::null()) {
            if !pm.0.is_null() {
                let _ = PostMessageW(
                    Some(pm),
                    WM_SETTINGCHANGE,
                    WPARAM(SPI_SETWORKAREA.0 as usize),
                    LPARAM(0),
                );
            }
        }
        if let Some(dv) = find_desktop_defview() {
            let _ = PostMessageW(
                Some(dv),
                WM_SETTINGCHANGE,
                WPARAM(SPI_SETWORKAREA.0 as usize),
                LPARAM(0),
            );
            let lv_cls = to_wide("SysListView32");
            if let Ok(lv) = FindWindowExW(Some(dv), None, PCWSTR(lv_cls.as_ptr()), PCWSTR::null()) {
                if !lv.0.is_null() {
                    let _ = PostMessageW(
                        Some(lv),
                        WM_SETTINGCHANGE,
                        WPARAM(SPI_SETWORKAREA.0 as usize),
                        LPARAM(0),
                    );
                }
            }
        }
    }
}

/// Restores the primary monitor work area back to standard Windows defaults on exit / restore.
pub fn restore_default_work_area(taskbar_auto_hide: bool) {
    let (mon, _) = get_primary_monitor_rects();
    let bottom_reserve = if taskbar_auto_hide {
        0
    } else {
        // Measure the real physical Shell_TrayWnd height (DPI-aware for Win11 150%/200%/4K!)
        unsafe {
            let cls = to_wide("Shell_TrayWnd");
            FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null())
                .ok()
                .and_then(|h| {
                    let mut tr = RECT::default();
                    if !h.0.is_null() && GetWindowRect(h, &mut tr).is_ok() {
                        let th = tr.bottom - tr.top;
                        if (28..=140).contains(&th) && tr.bottom >= mon.bottom - 8 {
                            return Some(th);
                        }
                    }
                    None
                })
                .unwrap_or(48)
        }
    };
    let mut rc = RECT {
        left: mon.left,
        top: mon.top,
        right: mon.right,
        bottom: (mon.bottom - bottom_reserve).max(mon.top + 200),
    };
    unsafe {
        let _ = SystemParametersInfoW(
            SPI_SETWORKAREA,
            0,
            Some(&mut rc as *mut RECT as *mut _),
            SPIF_SENDCHANGE,
        );
    }
    notify_desktop_work_area_changed();
}

/// Opens the actual overflow chevron. Win+B/Enter can instead activate the first tray app.
/// Call on a COM-initialized background thread.
pub fn open_native_system_tray(logger: std::sync::Arc<macdesk_core::logger::Logger>) -> bool {
    crate::native_tray::reveal_native_tray_overflow(logger)
}

/// Whether the Windows overflow flyout is currently shown, so the UI can offer 关闭 instead of 打开.
pub fn native_system_tray_visible() -> bool {
    crate::native_tray::native_tray_overflow_visible()
}

/// Hides the revealed overflow flyout; returns `false` when nothing was on screen.
pub fn close_native_system_tray() -> bool {
    crate::native_tray::close_native_tray_overflow()
}

/// Identifies known gaming/hardware-monitoring HUD overlay windows (such as GamePP / 游戏加加,
/// RTSS / MSI Afterburner, NVIDIA Share Overlay, Overwolf, PresentMon) so they never pollute the Dock.
pub fn is_known_hud_overlay_window(
    exe_path: &str,
    class_name: &str,
    title: &str,
    is_borderless_or_topmost: bool,
) -> bool {
    let stem = std::path::Path::new(exe_path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    let cls_low = class_name.to_ascii_lowercase();
    let title_low = title.to_ascii_lowercase();

    // GamePP (游戏加加) desktop hardware monitor / FPS HUD / overlay windows
    let is_gamepp = stem.starts_with("gamepp")
        || cls_low.contains("gamepp")
        || title_low.contains("gamepp")
        || (title.contains("游戏加加") && is_borderless_or_topmost);
    if is_gamepp && (is_borderless_or_topmost || stem != "gamepp" && stem != "gamepp64") {
        return true;
    }
    // Always suppress dedicated GamePP HUD/overlay/monitor helper executables
    if matches!(
        stem.as_str(),
        "gamepphud"
            | "gameppmonitor"
            | "gameppoverlay"
            | "gameppserver"
            | "gameppservice"
            | "gameppdesk"
            | "gameppwidget"
            | "rtss"
            | "rtsshooksloader"
            | "rtsshooksloader64"
            | "nvidia share"
            | "nvidia overlay"
            | "nvdisplay.container"
            | "presentmon"
            | "fpsmonitor"
            | "gamebar"
            | "gamebarftserver"
    ) {
        return true;
    }
    // GamePP main process desktop monitoring HUD (often topmost or titled with FPS/监控/桌面监控)
    if (stem == "gamepp" || stem == "gamepp64")
        && (is_borderless_or_topmost
            || title_low.contains("fps")
            || title_low.contains("hud")
            || title_low.contains("overlay")
            || title.contains("监控")
            || title.contains("悬浮"))
    {
        return true;
    }
    false
}

static DISPLAY_GAMMA_STATE: OnceLock<Mutex<(bool, u8, u8)>> = OnceLock::new();

fn apply_display_gamma() {
    let (ns_enabled, warmth_pct, bri_pct) = *DISPLAY_GAMMA_STATE
        .get_or_init(|| Mutex::new((false, 0, 100)))
        .lock();
    unsafe {
        let w = if ns_enabled {
            (warmth_pct.clamp(0, 100) as f32) / 100.0
        } else {
            0.0
        };
        // Smooth warm amber curve matching macOS Night Shift, composed cleanly with optional
        // software gamma brightness fallback (28%..100% so screen never goes unreadable black).
        let bri_scale = if bri_pct >= 100 {
            1.0f32
        } else {
            0.28 + 0.72 * (bri_pct as f32 / 100.0)
        };
        let r_scale = 1.0f32 * bri_scale;
        let g_scale = (1.0 - 0.22 * w) * bri_scale;
        let b_scale = (1.0 - 0.56 * w) * bri_scale;

        let mut ramp = [[0u16; 256]; 3];
        for i in 0..256 {
            let base = (i * 257) as f32;
            ramp[0][i] = (base * r_scale).clamp(0.0, 65535.0) as u16;
            ramp[1][i] = (base * g_scale).clamp(0.0, 65535.0) as u16;
            ramp[2][i] = (base * b_scale).clamp(0.0, 65535.0) as u16;
        }
        let hdc = GetDC(None);
        if !hdc.is_invalid() {
            let _ = SetDeviceGammaRamp(hdc, ramp.as_ptr() as *const _);
            ReleaseDC(None, hdc);
        }
    }
}

pub fn set_night_shift(enabled: bool, warmth_pct: u8) {
    {
        let mut st = DISPLAY_GAMMA_STATE
            .get_or_init(|| Mutex::new((false, 0, 100)))
            .lock();
        st.0 = enabled;
        st.1 = warmth_pct.min(100);
    }
    apply_display_gamma();
}

pub fn set_gamma_brightness(pct: u8) {
    let pct = pct.min(100);
    {
        let mut st = DISPLAY_GAMMA_STATE
            .get_or_init(|| Mutex::new((false, 0, 100)))
            .lock();
        if st.2 == pct {
            return;
        }
        st.2 = pct;
    }
    apply_display_gamma();
}

pub fn get_gamma_brightness() -> u8 {
    DISPLAY_GAMMA_STATE
        .get_or_init(|| Mutex::new((false, 0, 100)))
        .lock()
        .2
}

fn find_desktop_defview() -> Option<HWND> {
    unsafe {
        let progman_cls = to_wide("Progman");
        let defview_cls = to_wide("SHELLDLL_DefView");
        if let Ok(pm) = FindWindowW(PCWSTR(progman_cls.as_ptr()), PCWSTR::null()) {
            if let Ok(dv) = FindWindowExW(Some(pm), None, PCWSTR(defview_cls.as_ptr()), PCWSTR::null()) {
                if !dv.0.is_null() {
                    return Some(dv);
                }
            }
        }
        let worker_cls = to_wide("WorkerW");
        let mut after = HWND::default();
        loop {
            match FindWindowExW(None, Some(after), PCWSTR(worker_cls.as_ptr()), PCWSTR::null()) {
                Ok(w) if !w.0.is_null() => {
                    if let Ok(dv) = FindWindowExW(Some(w), None, PCWSTR(defview_cls.as_ptr()), PCWSTR::null()) {
                        if !dv.0.is_null() {
                            return Some(dv);
                        }
                    }
                    after = w;
                }
                _ => break,
            }
        }
    }
    None
}

pub fn get_desktop_icons_visible() -> bool {
    unsafe {
        if let Some(dv) = find_desktop_defview() {
            let lv_cls = to_wide("SysListView32");
            if let Ok(lv) = FindWindowExW(Some(dv), None, PCWSTR(lv_cls.as_ptr()), PCWSTR::null()) {
                if !lv.0.is_null() {
                    return IsWindowVisible(lv).as_bool();
                }
            }
        }
    }
    true
}

pub fn set_desktop_icons_visible(visible: bool) {
    if get_desktop_icons_visible() == visible {
        return;
    }
    unsafe {
        if let Some(dv) = find_desktop_defview() {
            let mut _res = 0usize;
            let _ = SendMessageTimeoutW(
                dv,
                WM_COMMAND,
                WPARAM(0x7402),
                LPARAM(0),
                SMTO_ABORTIFHUNG,
                400,
                Some(&mut _res),
            );
        }
    }
}

pub fn set_keep_awake(enabled: bool) {
    unsafe {
        let flags = if enabled {
            ES_CONTINUOUS | ES_SYSTEM_REQUIRED | ES_DISPLAY_REQUIRED
        } else {
            ES_CONTINUOUS
        };
        SetThreadExecutionState(flags);
    }
}

pub fn show_desktop() {
    crate::keyhook::arm_show_desktop_burst();
    unsafe {
        keybd_event(VK_LWIN.0 as u8, 0, KEYBD_EVENT_FLAGS(0), 0);
        keybd_event(VK_D.0 as u8, 0, KEYBD_EVENT_FLAGS(0), 0);
        keybd_event(VK_D.0 as u8, 0, KEYEVENTF_KEYUP, 0);
        keybd_event(VK_LWIN.0 as u8, 0, KEYEVENTF_KEYUP, 0);
    }
}

/// Windows hides hibernate on many desktops (`powercfg /h off`), and `SetSuspendState(hibernate)`
/// silently degrades to sleep. Read the same switch the system power menu uses so the Control
/// Center can offer 休眠 only where it does something.
pub fn hibernate_available() -> bool {
    unsafe {
        let subkey = to_wide("SYSTEM\\CurrentControlSet\\Control\\Power");
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_LOCAL_MACHINE,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return false;
        }
        let name = to_wide("HibernateEnabled");
        let mut value: u32 = 0;
        let mut size = 4u32;
        let ok = RegQueryValueExW(
            hkey,
            PCWSTR(name.as_ptr()),
            None,
            None,
            Some(&mut value as *mut u32 as *mut u8),
            Some(&mut size),
        )
        .is_ok();
        let _ = RegCloseKey(hkey);
        ok && value != 0
    }
}

pub fn power_action(action: &str) {
    use std::os::windows::process::CommandExt;
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    unsafe {
        match action {
            "lock" => {
                let _ = LockWorkStation();
            }
            "sleep" => {
                // Direct Win32 PowrProf call (avoids rundll32 calling-convention ABI bug that
                // accidentally passed hibernate=true on x64 systems!).
                let _ = SetSuspendState(false, false, false);
            }
            "hibernate" => {
                // `shutdown /h` enables SeShutdownPrivilege itself, so a non-elevated MacDesk can
                // still hibernate; the direct call stays as a fallback when shutdown.exe is pinned.
                if std::process::Command::new("shutdown.exe")
                    .args(["/h"])
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn()
                    .is_err()
                {
                    let _ = SetSuspendState(true, false, false);
                }
            }
            "restart" => {
                if std::process::Command::new("shutdown.exe")
                    .args(["/r", "/t", "0"])
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn()
                    .is_err()
                {
                    let _ = ExitWindowsEx(EWX_REBOOT, SHTDN_REASON_MAJOR_OTHER);
                }
            }
            "shutdown" => {
                if std::process::Command::new("shutdown.exe")
                    .args(["/s", "/t", "0"])
                    .creation_flags(CREATE_NO_WINDOW)
                    .spawn()
                    .is_err()
                {
                    let _ = ExitWindowsEx(EWX_SHUTDOWN, SHTDN_REASON_MAJOR_OTHER);
                }
            }
            _ => {}
        }
    }
}

/// Returns `true` if left, right, or middle mouse button is currently held down globally.
pub fn is_any_mouse_button_down() -> bool {
    unsafe {
        ((GetAsyncKeyState(VK_LBUTTON.0 as i32) as u16) & 0x8000) != 0
            || ((GetAsyncKeyState(VK_RBUTTON.0 as i32) as u16) & 0x8000) != 0
            || ((GetAsyncKeyState(VK_MBUTTON.0 as i32) as u16) & 0x8000) != 0
    }
}

pub fn get_current_username() -> String {
    std::env::var("USERNAME")
        .or_else(|_| std::env::var("USER"))
        .unwrap_or_else(|_| "用户".into())
}

pub fn snapshot_original_system_state() -> OriginalSystemSnapshot {
    let taskbar_visible = unsafe {
        let cls = to_wide("Shell_TrayWnd");
        FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null())
            .map(|h| IsWindowVisible(h).as_bool())
            .unwrap_or(true)
    };
    OriginalSystemSnapshot {
        taskbar_auto_hide: get_taskbar_auto_hide(),
        taskbar_visible,
        dark_mode: is_os_dark_mode(),
        desktop_icons_visible: get_desktop_icons_visible(),
        wallpaper_path: get_current_wallpaper_path(),
    }
}

pub fn restore_original_system_state(orig: &OriginalSystemSnapshot) {
    crate::osd_suppress::set_taskbar_guard_hidden(false);
    set_secondary_taskbars_hidden(false);
    set_gamma_brightness(100);
    set_night_shift(false, 0);
    set_keep_awake(false);
    set_desktop_icons_visible(orig.desktop_icons_visible);
    set_os_dark_mode(orig.dark_mode);
    // ALWAYS restore native Windows taskbar visible while faithfully restoring the user's
    // original OS auto-hide state (with Explorer auto-hide resync if enabled!).
    set_taskbar_mode_explicit(
        if orig.taskbar_auto_hide {
            "autohide"
        } else {
            "normal"
        },
        !orig.taskbar_auto_hide,
    );
    restore_default_work_area(orig.taskbar_auto_hide);
}

pub fn get_cursor_pos() -> (i32, i32) {
    unsafe {
        use windows::Win32::UI::WindowsAndMessaging::GetCursorPos;
        let mut pt = POINT::default();
        if GetCursorPos(&mut pt).is_ok() {
            (pt.x, pt.y)
        } else {
            (0, 0)
        }
    }
}

pub fn get_pixel_rgb(x: i32, y: i32) -> (u8, u8, u8) {
    let grid = sample_screen_grid_9x9(x, y);
    grid[40]
}

/// Captures a 9x9 desktop pixel neighborhood in ONE single `BitBlt` into a 32-bit DIBSection
/// (~0.2ms instead of 81 sequential DWM-flushing `GetPixel` calls taking 25-120ms!).
pub fn sample_screen_grid_9x9(cx: i32, cy: i32) -> [(u8, u8, u8); 81] {
    let mut out = [(0u8, 0u8, 0u8); 81];
    unsafe {
        let screen_dc = GetDC(None);
        if screen_dc.is_invalid() {
            return out;
        }
        let mem_dc = CreateCompatibleDC(Some(screen_dc));
        if mem_dc.is_invalid() {
            ReleaseDC(None, screen_dc);
            return out;
        }
        let bmi = BITMAPINFO {
            bmiHeader: BITMAPINFOHEADER {
                biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
                biWidth: 9,
                biHeight: -9,
                biPlanes: 1,
                biBitCount: 32,
                biCompression: BI_RGB.0,
                ..Default::default()
            },
            ..Default::default()
        };
        let mut bits: *mut core::ffi::c_void = std::ptr::null_mut();
        if let Ok(hbmp) = CreateDIBSection(Some(mem_dc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) {
            if !hbmp.is_invalid() && !bits.is_null() {
                let prev = SelectObject(mem_dc, hbmp.into());
                if BitBlt(mem_dc, 0, 0, 9, 9, Some(screen_dc), cx - 4, cy - 4, SRCCOPY).is_ok() {
                    let px = std::slice::from_raw_parts(bits as *const u8, 81 * 4);
                    for i in 0..81 {
                        let o = i * 4;
                        out[i] = (px[o + 2], px[o + 1], px[o]);
                    }
                }
                let _ = SelectObject(mem_dc, prev);
            }
            let _ = DeleteObject(hbmp.into());
        }
        let _ = DeleteDC(mem_dc);
        ReleaseDC(None, screen_dc);
    }
    out
}

pub fn copy_text_to_clipboard(text: &str) {
    unsafe {
        use windows::Win32::Foundation::GlobalFree;
        use windows::Win32::System::DataExchange::{
            CloseClipboard, EmptyClipboard, OpenClipboard, SetClipboardData,
        };
        use windows::Win32::System::Memory::{GlobalAlloc, GlobalLock, GlobalUnlock, GMEM_MOVEABLE};
        if OpenClipboard(None).is_err() {
            return;
        }
        let _ = EmptyClipboard();
        let wide = to_wide(text);
        let bytes = wide.len() * 2;
        if let Ok(hmem) = GlobalAlloc(GMEM_MOVEABLE, bytes) {
            let ptr = GlobalLock(hmem);
            if !ptr.is_null() {
                std::ptr::copy_nonoverlapping(wide.as_ptr() as *const u8, ptr as *mut u8, bytes);
                let _ = GlobalUnlock(hmem);
                // CF_UNICODETEXT = 13; OS owns hmem ONLY on Ok!
                if SetClipboardData(13, Some(windows::Win32::Foundation::HANDLE(hmem.0))).is_err() {
                    let _ = GlobalFree(Some(hmem));
                }
            } else {
                let _ = GlobalFree(Some(hmem));
            }
        }
        let _ = CloseClipboard();
    }
}

/// Reads plain UTF-16 text from Windows clipboard (on-demand only, zero background polling).
pub fn get_clipboard_text() -> Option<String> {
    unsafe {
        use windows::Win32::Foundation::HGLOBAL;
        use windows::Win32::System::DataExchange::{
            CloseClipboard, GetClipboardData, OpenClipboard,
        };
        use windows::Win32::System::Memory::{GlobalLock, GlobalSize, GlobalUnlock};
        if OpenClipboard(None).is_err() {
            return None;
        }
        let mut result = None;
        // CF_UNICODETEXT = 13
        if let Ok(h) = GetClipboardData(13) {
            if !h.0.is_null() {
                let hmem = HGLOBAL(h.0);
                let byte_len = GlobalSize(hmem);
                let ptr = GlobalLock(hmem) as *const u16;
                if !ptr.is_null() {
                    if byte_len >= 2 {
                        let max_u16 = (byte_len / 2).min(4096);
                        let slice = std::slice::from_raw_parts(ptr, max_u16);
                        let end = slice.iter().position(|&c| c == 0).unwrap_or(slice.len());
                        let s = String::from_utf16_lossy(&slice[..end]).trim().to_string();
                        if !s.is_empty() {
                            result = Some(s);
                        }
                    }
                    let _ = GlobalUnlock(hmem);
                }
            }
        }
        let _ = CloseClipboard();
        result
    }
}

pub fn get_window_text_by_hwnd(hwnd_id: isize) -> String {
    let hwnd = hwnd_from_isize(hwnd_id);
    get_window_title(hwnd)
}

pub fn read_wide_to_str(buf: &[u16]) -> String {
    from_wide_slice(buf)
}

/// Full pre-cockpit placement snapshot of a real native window (`WINDOWPLACEMENT` + topmost state)
/// so mounting a live interactive window inside Stage Wall NEVER alters the user's desktop layout
/// once the window is released or the cockpit closes!
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RealWindowSnapshot {
    pub hwnd: isize,
    pub pid: u32,
    pub normal_rect: ScreenRect,
    pub flags: u32,
    pub was_topmost: bool,
    pub was_iconic: bool,
    pub was_zoomed: bool,
    pub was_hidden: bool,
}

/// Captures a window's complete `WINDOWPLACEMENT`, visibility & topmost Z-order before temporary cockpit mounting.
pub fn snapshot_real_window(hwnd_id: isize) -> Option<RealWindowSnapshot> {
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        let pid = window_process_id(hwnd_id);
        if pid == 0 {
            return None;
        }
        let mut wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            ..Default::default()
        };
        if GetWindowPlacement(hwnd, &mut wp).is_err() {
            return None;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        let was_iconic = IsIconic(hwnd).as_bool();
        let was_hidden = !IsWindowVisible(hwnd).as_bool();
        // A minimized/hidden window's topmost bit is stale for desktop-restore purposes,
        // and a flag set by MacDesk's own transient focus aid is not part of the user's
        // pre-cockpit layout. Preserve genuine topmost only for live visible windows.
        let was_topmost = (ex & WS_EX_TOPMOST.0 as isize) != 0
            && !was_iconic
            && !was_hidden
            && !transient_topmost_contains(hwnd_id);
        let was_zoomed = IsZoomed(hwnd).as_bool();
        Some(RealWindowSnapshot {
            hwnd: hwnd_id,
            pid,
            normal_rect: ScreenRect {
                left: wp.rcNormalPosition.left,
                top: wp.rcNormalPosition.top,
                right: wp.rcNormalPosition.right,
                bottom: wp.rcNormalPosition.bottom,
            },
            flags: wp.flags.0,
            was_topmost,
            was_iconic,
            was_zoomed,
            was_hidden,
        })
    }
}

/// Computes Windows 10/11 invisible DWM resize-shadow border padding `(left, top, right, bottom)`
/// so a mounted real window's VISIBLE border aligns pixel-perfect flush inside a cockpit card!
fn dwm_invisible_border_insets(hwnd: HWND) -> (i32, i32, i32, i32) {
    unsafe {
        let mut wr = RECT::default();
        let mut frame = RECT::default();
        if GetWindowRect(hwnd, &mut wr).is_ok()
            && DwmGetWindowAttribute(
                hwnd,
                DWMWA_EXTENDED_FRAME_BOUNDS,
                &mut frame as *mut RECT as *mut _,
                std::mem::size_of::<RECT>() as u32,
            )
            .is_ok()
        {
            (
                (frame.left - wr.left).clamp(0, 16),
                (frame.top - wr.top).clamp(0, 16),
                (wr.right - frame.right).clamp(0, 16),
                (wr.bottom - frame.bottom).clamp(0, 16),
            )
        } else {
            (0, 0, 0, 0)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StageMountOutcome {
    Mounted,
    /// Positioned at the exact Stage slot but deliberately left below the topmost cockpit
    /// until the new cockpit frame has been committed. The caller promotes it immediately
    /// after commit so Strip page switches do not pop windows in one by one over the old
    /// frame (or flash an empty card before the new frame lands).
    Prepared,
    /// The window is alive but transiently cannot be placed (minimized/unminimizing,
    /// cloaked, hidden by the client, or in the middle of a DWM animation). Keep the
    /// original snapshot and retry; this is very different from a UIPI refusal.
    Deferred,
    /// Windows rejected the placement or could not keep the window in the topmost band
    /// (typically an elevated target, or a silent no-op on `WS_EX_TOPMOST`). The caller
    /// restores the window and falls back to the live DWM preview instead of leaving a
    /// positioned-but-covered window on a blank card.
    Refused,
}

/// Returns true only while a previously mounted real window is actually present as the
/// interactive foreground of its Stage slot. Merely having an entry in the cockpit's cached
/// `mounted_rects` is not proof: the user or OS can minimize, restore, demote, hide or move
/// the real HWND at any time. In particular a minimized window keeps its cached slot intact
/// and remains `IsWindowVisible`, so without this live check the hero area stays blank.
pub fn stage_window_is_mounted_in_slot(hwnd_id: isize, target: ScreenRect) -> bool {
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if !IsWindow(Some(hwnd)).as_bool()
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
            || IsZoomed(hwnd).as_bool()
            || is_cloaked(hwnd)
        {
            return false;
        }
        if !window_has_topmost(hwnd) {
            return false;
        }
    }
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        let mut actual = RECT::default();
        if GetWindowRect(hwnd, &mut actual).is_err() {
            return false;
        }
        // Only reject a window that is no longer centred on its card (e.g. it was moved
        // back by its client or ended up on another display). Do NOT require exact
        // equality with the slot: Stage Wall deliberately allows the user to resize or
        // move a mounted window freely *inside* its gold slot via the confinement hook.
        let cx = actual.left + (actual.right - actual.left) / 2;
        let cy = actual.top + (actual.bottom - actual.top) / 2;
        cx >= target.left && cx < target.right && cy >= target.top && cy < target.bottom
    }
}

fn window_has_topmost(hwnd: HWND) -> bool {
    unsafe { (GetWindowLongPtrW(hwnd, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) != 0 }
}

fn clear_stale_hidden_topmost(hwnd: HWND) {
    let stale = window_has_topmost(hwnd)
        && unsafe { !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() };
    if stale {
        unsafe {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_NOTOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}

fn transient_topmost_set() -> &'static Mutex<HashSet<isize>> {
    static SET: OnceLock<Mutex<HashSet<isize>>> = OnceLock::new();
    SET.get_or_init(|| Mutex::new(HashSet::new()))
}

fn transient_topmost_contains(hwnd_id: isize) -> bool {
    transient_topmost_set().lock().contains(&hwnd_id)
}

fn set_transient_topmost(hwnd_id: isize, active: bool) {
    let mut set = transient_topmost_set().lock();
    if active {
        set.insert(hwnd_id);
    } else {
        set.remove(&hwnd_id);
    }
}

/// Puts a real window into the topmost band without trusting `SetWindowPos`'s BOOL alone.
/// Windows can return success while silently leaving `WS_EX_TOPMOST` clear when the caller
/// is not the foreground process (commonly seen when Explorer/system windows take the
/// foreground around a cross-monitor transfer). Plain HWND_TOP retries are still ignored
/// for an already-backgrounded target; the reliable path is to bring that window foreground
/// first (explicit user transfer / first adoption only), then set TOPMOST and read it back.
/// `allow_foreground` is false for periodic background health checks so they can never pull
/// keyboard focus away from the application the user is working in.
fn promote_window_to_topmost(hwnd: HWND, no_activate: bool, allow_foreground: bool) -> bool {
    unsafe {
        if window_has_topmost(hwnd) {
            return true;
        }
        let flags = if no_activate {
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE
        } else {
            SWP_NOMOVE | SWP_NOSIZE
        };
        for _ in 0..2 {
            let _ = SetWindowPos(hwnd, Some(HWND_TOP), 0, 0, 0, 0, flags);
            let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
            if window_has_topmost(hwnd) {
                return true;
            }
        }
        if !allow_foreground {
            return false;
        }
        let previous_foreground = GetForegroundWindow();
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        for _ in 0..2 {
            // Do not pass SWP_NOACTIVATE here: Windows only performs the silent background
            // topmost promotion after the target has actually been made foreground.
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE,
            );
            if window_has_topmost(hwnd) {
                return true;
            }
        }
        if !previous_foreground.0.is_null() && previous_foreground != hwnd {
            let _ = SetForegroundWindow(previous_foreground);
        }
        false
    }
}

/// Sets or clears `DWMWA_TRANSITIONS_FORCEDISABLED` on one target window. Returns whether
/// DWM accepted the attribute; failures are non-fatal because direct placement still works.
fn set_window_transitions_disabled(hwnd: HWND, disabled: bool) -> bool {
    let value = BOOL::from(disabled);
    unsafe {
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED,
            &value as *const BOOL as *const core::ffi::c_void,
            std::mem::size_of::<BOOL>() as u32,
        )
    }
    .is_ok()
}

/// Reads back `DWMWA_TRANSITIONS_FORCEDISABLED` if this Windows build allows querying it.
/// Microsoft documents the attribute for `DwmSetWindowAttribute`; `DwmGetWindowAttribute`
/// returns `E_INVALIDARG` here (write-only attribute), so callers fall back to the documented
/// default of `FALSE` (transitions enabled).
fn window_transitions_disabled(hwnd: HWND) -> Option<bool> {
    let mut value = BOOL(0);
    let ok = unsafe {
        DwmGetWindowAttribute(
            hwnd,
            DWMWA_TRANSITIONS_FORCEDISABLED,
            &mut value as *mut BOOL as *mut core::ffi::c_void,
            std::mem::size_of::<BOOL>() as u32,
        )
    }
    .is_ok();
    ok.then(|| value.as_bool())
}

/// Restores `DWMWA_TRANSITIONS_FORCEDISABLED` on the target window on drop.
///
/// Stage mount/restore previously suspended animations with the global
/// `SystemParametersInfoW(SPI_SETANIMATION)` preference, which could remain disabled for the
/// whole session if MacDesk crashed before Drop. This guard instead scopes the suppression to
/// the single target window through `DWMWA_TRANSITIONS_FORCEDISABLED`, only affecting DWM
/// transitions on that window during placement; it never touches any global animation setting.
pub struct WindowTransitionsGuard {
    hwnd: HWND,
    restore: Option<BOOL>,
}

impl Drop for WindowTransitionsGuard {
    fn drop(&mut self) {
        if let Some(previous) = self.restore.take() {
            let _ = set_window_transitions_disabled(self.hwnd, previous.as_bool());
        }
    }
}

/// Disables DWM transitions on `hwnd` while the returned guard is held, then restores the
/// window's prior attribute on drop. Because the attribute is write-only on current Windows
/// (`DwmGetWindowAttribute` returns `E_INVALIDARG`), an unreadable prior value falls back to
/// the documented default `FALSE` (transitions enabled). If the set call fails the guard is a
/// no-op and callers still proceed with direct placement.
pub fn suppress_window_transitions(hwnd: HWND) -> WindowTransitionsGuard {
    let previous = window_transitions_disabled(hwnd).unwrap_or(false);
    let applied = set_window_transitions_disabled(hwnd, true);
    WindowTransitionsGuard {
        hwnd,
        restore: applied.then(|| BOOL::from(previous)),
    }
}

/// Mounts a real interactive native window (`真窗`) directly above the Stage Wall Cockpit at exact
/// visible coordinates `target`, compensating DWM invisible shadow borders cleanly.
/// A minimized/zoomed window is restored first. If DWM is still animating it, report
/// `Deferred` so the cockpit retries later instead of permanently treating it as UIPI-blocked.
pub fn mount_real_window_in_stage(
    hwnd_id: isize,
    target: ScreenRect,
    activate: bool,
    allow_foreground: bool,
) -> StageMountOutcome {
    place_real_window_in_stage(hwnd_id, target, activate, allow_foreground, true)
}

/// Positions a real window at its exact Stage slot while leaving it below the topmost cockpit.
/// Pair with [`promote_prepared_real_window_in_stage`] after `commit_composition()`.
pub fn prepare_real_window_in_stage(
    hwnd_id: isize,
    target: ScreenRect,
    activate: bool,
    allow_foreground: bool,
) -> StageMountOutcome {
    place_real_window_in_stage(hwnd_id, target, activate, allow_foreground, false)
}

/// Promotes a window positioned by [`prepare_real_window_in_stage`] into the topmost band above
/// the cockpit. This is intentionally a no-move/no-resize call so it is cheap after commit.
pub fn promote_prepared_real_window_in_stage(
    hwnd_id: isize,
    no_activate: bool,
    allow_foreground: bool,
) -> bool {
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if !IsWindow(Some(hwnd)).as_bool()
            || !IsWindowVisible(hwnd).as_bool()
            || IsIconic(hwnd).as_bool()
            || is_cloaked(hwnd)
        {
            return false;
        }
        promote_window_to_topmost(hwnd, no_activate, allow_foreground)
            && !IsIconic(hwnd).as_bool()
            && !is_cloaked(hwnd)
    }
}

fn place_real_window_in_stage(
    hwnd_id: isize,
    target: ScreenRect,
    activate: bool,
    allow_foreground: bool,
    promote: bool,
) -> StageMountOutcome {
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        // The client may have hidden itself (or DWM may be mid-animation) since the last render.
        if !IsWindow(Some(hwnd)).as_bool()
            || !IsWindowVisible(hwnd).as_bool()
            || is_cloaked(hwnd)
        {
            return StageMountOutcome::Deferred;
        }
        let restoring_state = IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool();
        let _transitions_guard =
            restoring_state.then(|| suppress_window_transitions(hwnd));
        if restoring_state {
            // Never replay the window's old maximize/minimize/restore animation on top of
            // the cockpit. ShowWindow(SW_RESTORE/SW_SHOWNORMAL) animates from the old
            // desktop geometry through DWM (above the topmost Stage frame) and the
            // follow-up SetWindowPos is then a second visible move. SetWindowPlacement
            // atomically restores directly into the target rectangle with no animation;
            // the temporary raw rectangle is then refined (still before topmost promotion)
            // using the normal-state DWM shadow insets.
            // A genuinely topmost app (or a window left topmost by an interrupted session)
            // would stay visible above the cockpit during the raw target placement below,
            // exposing the 1-16px shadow-border correction as a visible second shift. Drop
            // topmost for the placement and let the readback-checked promotion restore it
            // once the geometry is exact.
            if window_has_topmost(hwnd) {
                let _ = SetWindowPos(
                    hwnd,
                    Some(HWND_NOTOPMOST),
                    0,
                    0,
                    0,
                    0,
                    SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
                );
            }
            let mut placement = WINDOWPLACEMENT {
                length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            if GetWindowPlacement(hwnd, &mut placement).is_err() {
                return StageMountOutcome::Deferred;
            }
            placement.flags =
                windows::Win32::UI::WindowsAndMessaging::WINDOWPLACEMENT_FLAGS(0);
            placement.showCmd = if activate {
                SW_SHOWNORMAL.0 as u32
            } else {
                SW_SHOWNOACTIVATE.0 as u32
            };
            placement.rcNormalPosition = RECT {
                left: target.left,
                top: target.top,
                right: target.right,
                bottom: target.bottom,
            };
            if SetWindowPlacement(hwnd, &placement).is_err() {
                return StageMountOutcome::Deferred;
            }
            // Do not report a mount while the HWND is still iconic/maximized or cloaked:
            // the cached rect would otherwise outlive the failed restore and leave an
            // empty hero until the next manual action.
            if IsIconic(hwnd).as_bool() || is_cloaked(hwnd) {
                return StageMountOutcome::Deferred;
            }
            if IsZoomed(hwnd).as_bool() {
                // SetWindowPlacement should have normalized a zoomed window. If a shell/UWP
                // frame ignored that show state, finish the restore only after the placement
                // already moved the normal rect onto the target, so it cannot animate through
                // the previous desktop geometry.
                let _ = ShowWindow(hwnd, SW_RESTORE);
                if IsIconic(hwnd).as_bool() || IsZoomed(hwnd).as_bool() || is_cloaked(hwnd) {
                    return StageMountOutcome::Deferred;
                }
            }
        }
        if !promote && window_has_topmost(hwnd) {
            // Hide the prepared window behind the topmost cockpit without changing its
            // geometry yet. Doing this before the exact placement keeps the window invisible
            // for the whole prepare phase, so it cannot pop over the outgoing Strip frame.
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_NOTOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
        let (pl, pt, pr, pb) = dwm_invisible_border_insets(hwnd);
        let x = target.left - pl;
        let y = target.top - pt;
        let w = (target.width() + pl + pr).max(160);
        let h = (target.height() + pt + pb).max(120);
        let (flags, no_activate_promotion) = if activate {
            (Default::default(), false)
        } else {
            (SWP_NOACTIVATE, true)
        };
        // Position into the normal band first. If the window was already reliably topmost,
        // keep it there; otherwise place it at the top of its band and then promote with a
        // readback-checked level change (a bare HWND_TOPMOST from a non-foreground caller can
        // silently be a no-op on Windows, leaving e.g. Explorer hidden behind the cockpit).
        let insert_after = if promote && window_has_topmost(hwnd) {
            HWND_TOPMOST
        } else {
            HWND_TOP
        };
        if SetWindowPos(hwnd, Some(insert_after), x, y, w, h, flags).is_err() {
            return StageMountOutcome::Refused;
        }
        if !promote {
            if IsIconic(hwnd).as_bool() || is_cloaked(hwnd) {
                return StageMountOutcome::Deferred;
            }
            return StageMountOutcome::Prepared;
        }
        if !promote_window_to_topmost(hwnd, no_activate_promotion, allow_foreground) {
            // Do not report a mount that Windows silently ignored: the caller will restore
            // the desktop placement and use the live DWM preview instead of a blank card.
            return StageMountOutcome::Refused;
        }
        if IsIconic(hwnd).as_bool() || is_cloaked(hwnd) {
            return StageMountOutcome::Deferred;
        }
        if activate && IsWindowVisible(hwnd).as_bool() {
            let _ = focus_window(hwnd_id);
        }
        StageMountOutcome::Mounted
    }
}

/// Keeps the Stage Wall backdrop strictly BELOW ALL currently mounted real windows (and ABOVE the
/// desktop/unmounted apps) with ZERO redundant third-party `SetWindowPos` calls:
/// 1) Only promotes a mounted window if it lacks `WS_EX_TOPMOST`.
/// 2) Walks `GW_HWNDNEXT` downward from `stage_hwnd` within the topmost band.
/// 3) If NO mounted window is below `stage_hwnd`, does NOTHING (0 Win32 calls, 0 flicker!).
/// 4) Otherwise moves ONLY our own `stage_hwnd` directly after the lowest mounted window in 1 call!
pub fn sync_stage_below_real_windows(stage_hwnd_id: isize, mounted_hwnds: &[isize]) {
    unsafe {
        let stage_hwnd = hwnd_from_isize(stage_hwnd_id);
        if !IsWindow(Some(stage_hwnd)).as_bool() || mounted_hwnds.is_empty() {
            return;
        }
        // Ensure our own backdrop stays in the topmost band
        if !window_has_topmost(stage_hwnd) {
            let _ = promote_window_to_topmost(stage_hwnd, true, false);
        }

        // Only promote mounted windows that actually lost WS_EX_TOPMOST; skip UIPI windows cleanly
        let mut topmost_mounted: HashSet<isize> = HashSet::with_capacity(mounted_hwnds.len());
        for &h_id in mounted_hwnds {
            let h = hwnd_from_isize(h_id);
            if !IsWindow(Some(h)).as_bool() {
                continue;
            }
            if !window_has_topmost(h) {
                if !promote_window_to_topmost(h, true, false) {
                    continue;
                }
            }
            topmost_mounted.insert(h_id);
        }
        if topmost_mounted.is_empty() {
            return;
        }

        // Walk downward from stage_hwnd within the topmost band: if no mounted window sits below
        // stage_hwnd, Z-order is already 100% valid — perform ZERO SetWindowPos calls!
        let mut lowest_below: Option<HWND> = None;
        let mut cur = stage_hwnd;
        for _ in 0..512 {
            let Ok(next) = GetWindow(cur, GW_HWNDNEXT) else {
                break;
            };
            if next.0.is_null() {
                break;
            }
            if (GetWindowLongPtrW(next, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) == 0 {
                break;
            }
            if topmost_mounted.contains(&hwnd_to_isize(next)) {
                lowest_below = Some(next);
            }
            cur = next;
        }

        if let Some(after_all) = lowest_below {
            let _ = SetWindowPos(
                stage_hwnd,
                Some(after_all),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
        }
    }
}

/// Drops the cached DWM invisible-border insets for a real window at mount time so the
/// per-frame geometry fast path below does not re-query DWM while a card is being dragged.
pub fn stage_window_frame_insets(hwnd_id: isize) -> (i32, i32, i32, i32) {
    dwm_invisible_border_insets(hwnd_from_isize(hwnd_id))
}

/// Geometry-only update for an already mounted, verified-topmost real Stage window.
/// `SWP_ASYNCWINDOWPOS` posts the move to the target thread and returns immediately, so a
/// busy video/Chromium app can no longer stall the UI thread once per drag frame. Z-order is
/// deliberately untouched (`SWP_NOZORDER`): the window is already in the topmost band above
/// the cockpit.
pub fn reposition_mounted_window_in_stage(
    hwnd_id: isize,
    target: ScreenRect,
    insets: (i32, i32, i32, i32),
) -> bool {
    let (pl, pt, pr, pb) = insets;
    let x = target.left - pl;
    let y = target.top - pt;
    let w = (target.width() + pl + pr).max(160);
    let h = (target.height() + pt + pb).max(120);
    unsafe {
        SetWindowPos(
            hwnd_from_isize(hwnd_id),
            None,
            x,
            y,
            w,
            h,
            SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
        )
        .is_ok()
    }
}

/// Put the cockpit back at the head of the topmost band. Mounted real windows are re-raised
/// above it immediately afterwards by `sync_stage_below_real_windows`.
pub fn stage_is_topmost(stage_hwnd_id: isize) -> bool {
    let hwnd = hwnd_from_isize(stage_hwnd_id);
    unsafe { IsWindow(Some(hwnd)).as_bool() && window_has_topmost(hwnd) }
}

pub fn raise_stage_above_foreign_topmost(stage_hwnd_id: isize) {
    unsafe {
        let stage = hwnd_from_isize(stage_hwnd_id);
        if !IsWindow(Some(stage)).as_bool() {
            return;
        }
        let _ = SetWindowPos(
            stage,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        if !window_has_topmost(stage) {
            let _ = promote_window_to_topmost(stage, true, false);
        }
    }
}

/// Raises an already-mounted real window to the very top of the topmost band. Used only when
/// a foreign topmost window was sitting above the real-window layer: the cockpit is first
/// raised above that window, then the mounted windows are stacked back above the cockpit in
/// their deterministic top-to-bottom order.
pub fn raise_mounted_window_to_topmost(hwnd_id: isize) {
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_TOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// True when a visible, non-cloaked, foreign topmost window sits above the cockpit and is
/// not one of the cockpit's mounted real windows. Used by the low-frequency z-order health
/// tick so Stage can recover from later topmost steals without polling every frame.
pub fn stage_has_foreign_topmost_above(stage_hwnd_id: isize, mounted_hwnds: &[isize]) -> bool {
    unsafe {
        let stage = hwnd_from_isize(stage_hwnd_id);
        if !IsWindow(Some(stage)).as_bool() {
            return false;
        }
        let mut stage_rect = RECT::default();
        if GetWindowRect(stage, &mut stage_rect).is_err() {
            return false;
        }
        let own_pid = std::process::id();
        let mut cur = stage;
        for _ in 0..512 {
            let Ok(prev) = GetWindow(cur, GW_HWNDPREV) else {
                break;
            };
            if prev.0.is_null() {
                break;
            }
            cur = prev;
            if !IsWindowVisible(cur).as_bool() || IsIconic(cur).as_bool() || is_cloaked(cur) {
                continue;
            }
            if (GetWindowLongPtrW(cur, GWL_EXSTYLE) & WS_EX_TOPMOST.0 as isize) == 0 {
                break;
            }
            if mounted_hwnds.contains(&hwnd_to_isize(cur)) {
                continue;
            }
            let mut rect = RECT::default();
            if GetWindowRect(cur, &mut rect).is_err() {
                continue;
            }
            // Topmost windows on another monitor (and 1x1 helper windows such as
            // ThumbnailDeviceHelperWnd) cannot cover this cockpit. Ignoring them avoids
            // pointless z-order churn on every stage click.
            if rect.right <= rect.left
                || rect.bottom <= rect.top
                || rect.right - rect.left < 32
                || rect.bottom - rect.top < 32
                || rect.right <= stage_rect.left
                || rect.left >= stage_rect.right
                || rect.bottom <= stage_rect.top
                || rect.top >= stage_rect.bottom
            {
                continue;
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(cur, Some(&mut pid));
            if pid == own_pid {
                // Never fight our own secondary cockpit or HUD surfaces.
                continue;
            }
            return true;
        }
        false
    }
}

/// Atomically restores a real window to its exact pre-cockpit desktop `WINDOWPLACEMENT` (normal
/// rect + maximized/minimized state) and original topmost Z-order — 0% desktop layout mutation!
pub fn restore_real_window_snapshot(snap: RealWindowSnapshot) {
    unsafe {
        let hwnd = hwnd_from_isize(snap.hwnd);
        if !window_belongs_to_process(snap.hwnd, snap.pid) {
            return;
        }
        // Re-minimizing/re-maximizing an outgoing hero must not replay a minimize/maximize
        // storyboard above the fresh cockpit frame either.
        let _transitions_guard =
            (snap.was_iconic || snap.was_zoomed).then(|| suppress_window_transitions(hwnd));
        let z = if snap.was_topmost && !snap.was_iconic && !snap.was_hidden {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        let _ = SetWindowPos(
            hwnd,
            Some(z),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
        let wp = WINDOWPLACEMENT {
            length: std::mem::size_of::<WINDOWPLACEMENT>() as u32,
            flags: windows::Win32::UI::WindowsAndMessaging::WINDOWPLACEMENT_FLAGS(snap.flags),
            // Preserve client-owned hiding while undoing the stage's position and size.
            // Showing even briefly can leave chat windows visible without working input.
            showCmd: if snap.was_hidden || !IsWindowVisible(hwnd).as_bool() {
                SW_HIDE.0 as u32
            } else if snap.was_iconic {
                SW_SHOWMINNOACTIVE.0 as u32
            } else if snap.was_zoomed {
                SW_SHOWMAXIMIZED.0 as u32
            } else {
                SW_SHOWNOACTIVATE.0 as u32
            },
            ptMinPosition: POINT { x: -1, y: -1 },
            ptMaxPosition: POINT { x: -1, y: -1 },
            rcNormalPosition: RECT {
                left: snap.normal_rect.left,
                top: snap.normal_rect.top,
                right: snap.normal_rect.right,
                bottom: snap.normal_rect.bottom,
            },
        };
        let _ = SetWindowPlacement(hwnd, &wp);
    }
}

/// The user took over a Stage-mounted real window and dropped it on another display: restore
/// only the pre-Stage topmost flag while keeping the final placement the user just chose.
pub fn release_real_window_after_user_move(hwnd_id: isize, pid: u32, was_topmost: bool) {
    unsafe {
        if !window_belongs_to_process(hwnd_id, pid) {
            return;
        }
        let hwnd = hwnd_from_isize(hwnd_id);
        let z = if was_topmost {
            HWND_TOPMOST
        } else {
            HWND_NOTOPMOST
        };
        let _ = SetWindowPos(
            hwnd,
            Some(z),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
}

/// Captures a window's current ScreenRect so Cockpit `真窗` docking can restore it cleanly later.
pub fn get_window_screen_rect(hwnd_id: isize) -> Option<ScreenRect> {
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if !IsWindow(Some(hwnd)).as_bool() {
            return None;
        }
        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc).is_ok() {
            Some(ScreenRect {
                left: rc.left,
                top: rc.top,
                right: rc.right,
                bottom: rc.bottom,
            })
        } else {
            None
        }
    }
}

/// Docks a real native window directly above the Stage Wall Cockpit at `target` coordinates (`真窗` mode!).
pub fn dock_real_window_topmost(hwnd_id: isize, target: ScreenRect) {
    position_window_rect(hwnd_id, target);
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if IsWindow(Some(hwnd)).as_bool() {
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_TOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE,
            );
            focus_window(hwnd_id);
        }
    }
}

/// Releases a previously docked real window back to normal non-topmost z-order and original bounds.
pub fn undock_real_window(hwnd_id: isize, original_rect: Option<ScreenRect>) {
    unsafe {
        let hwnd = hwnd_from_isize(hwnd_id);
        if !IsWindow(Some(hwnd)).as_bool() {
            return;
        }
        let _ = SetWindowPos(
            hwnd,
            Some(HWND_NOTOPMOST),
            0,
            0,
            0,
            0,
            SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
        );
    }
    if let Some(rc) = original_rect {
        position_window_rect(hwnd_id, rc);
    }
}

/// Pure geometry helper: returns how many physical pixels a visible, non-autohide bottom
/// Windows taskbar occupies so the MacDesk Dock can float cleanly above it instead of being covered.
pub fn compute_bottom_taskbar_lift_px(
    screen_h: i32,
    tb_top: i32,
    tb_bottom: i32,
    visible: bool,
    autohide: bool,
) -> i32 {
    if !visible || autohide || screen_h <= 0 {
        return 0;
    }
    let h = tb_bottom - tb_top;
    if tb_bottom >= screen_h - 6 && tb_top > screen_h / 2 && h >= 16 && h <= screen_h / 3 {
        h
    } else {
        0
    }
}

/// Queries the live physical height of the primary monitor's bottom Windows taskbar (`Shell_TrayWnd`),
/// returning `0` when the taskbar is hidden, auto-hidden, or docked on the top/left/right edge.
pub fn primary_bottom_taskbar_height_px() -> i32 {
    if TASKBAR_CLIPPED_HIDDEN.load(Ordering::Acquire) {
        return 0;
    }
    let (mon, _) = get_primary_monitor_rects();
    let screen_h = mon.height();
    if screen_h <= 0 {
        return 0;
    }
    let autohide = get_taskbar_auto_hide();
    unsafe {
        let cls = to_wide("Shell_TrayWnd");
        let Ok(hwnd) = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null()) else {
            return 0;
        };
        if hwnd.0.is_null() {
            return 0;
        }
        let visible = IsWindowVisible(hwnd).as_bool();
        let mut rc = RECT::default();
        if GetWindowRect(hwnd, &mut rc).is_err() {
            return 0;
        }
        compute_bottom_taskbar_lift_px(
            screen_h,
            rc.top - mon.top,
            rc.bottom - mon.top,
            visible,
            autohide,
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn relaunch_command_extracts_exe_for_quoted_unquoted_and_arg_forms() {
        assert_eq!(
            relaunch_command_exe(r"C:\Program Files (x86)\Steam\steam.exe"),
            r"C:\Program Files (x86)\Steam\steam.exe",
            "Steam's unquoted RelaunchCommand keeps the whole path including spaces"
        );
        assert_eq!(
            relaunch_command_exe(
                r#""C:\Program Files\Google\Chrome\Application\chrome.exe" --profile-directory=Default"#
            ),
            r"C:\Program Files\Google\Chrome\Application\chrome.exe"
        );
        assert_eq!(
            relaunch_command_exe(r"C:\Apps\Tool.exe --flag value"),
            r"C:\Apps\Tool.exe"
        );
        assert_eq!(relaunch_command_exe("   "), "");
        assert_eq!(relaunch_command_exe(r#""unterminated"#), "");
    }

    #[test]
    fn fullscreen_detection_rejects_normal_maximize_and_secondary_monitor_windows() {
        let monitor = ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        let framed = WS_CAPTION.0 | WS_THICKFRAME.0;
        assert!(!fullscreen_geometry(monitor, monitor, true, framed));
        assert!(fullscreen_geometry(monitor, monitor, false, 0));
        assert!(fullscreen_geometry(monitor, monitor, true, WS_CAPTION.0));
        assert!(!fullscreen_geometry(
            ScreenRect { top: 32, ..monitor },
            monitor,
            false,
            0
        ));
        assert!(!fullscreen_geometry(
            ScreenRect {
                left: 1920,
                right: 3840,
                ..monitor
            },
            monitor,
            false,
            0
        ));
        assert!(!hidden_main_window_is_safe("Chrome_WidgetWin_1", ""));
        assert!(!hidden_main_window_is_safe("QtQWindowIcon", ""));
        assert!(hidden_main_window_is_safe("mmui::MainWindow", ""));
    }

    #[test]
    fn offscreen_real_window_rect_is_kept_for_dock_recovery() {
        let lost_chrome = ScreenRect {
            left: -21333,
            top: -21333,
            right: -20689,
            bottom: -21246,
        };
        assert!(!window_rect_is_ignorable_helper(lost_chrome, false));
        let parked = ScreenRect {
            left: -32000,
            top: -32000,
            right: -31356,
            bottom: -31913,
        };
        assert!(window_rect_is_ignorable_helper(parked, false));
        assert!(!window_rect_is_ignorable_helper(parked, true));
        let tiny = ScreenRect {
            left: 10,
            top: 10,
            right: 30,
            bottom: 100,
        };
        assert!(window_rect_is_ignorable_helper(tiny, false));
    }

    #[test]
    fn browser_strip_detection_uses_content_evidence_not_outer_size_alone() {
        let metrics = |w, h, content: Option<i32>| BrowserWindowMetrics {
            outer_width_px: w,
            outer_height_px: h,
            render_content_height_px: content,
            dpi: 96,
        };
        // Real BUGS.md #92/#93 corruption: outer 645x88 with the render widget gone/empty/
        // hidden (0 px or only a sliver below the usable-content threshold).
        assert!(browser_window_needs_repair(metrics(645, 88, Some(0))));
        assert!(browser_window_needs_repair(metrics(645, 88, Some(24))));
        // Probe unavailable: the unmistakable strip still hits the conservative fallback.
        assert!(browser_window_needs_repair(metrics(645, 88, None)));

        // User-resized normal windows keep their size whether the probe runs or not.
        assert!(!browser_window_needs_repair(metrics(1000, 280, Some(200))));
        assert!(!browser_window_needs_repair(metrics(1000, 280, None)));
        assert!(!browser_window_needs_repair(metrics(400, 700, Some(620))));
        assert!(!browser_window_needs_repair(metrics(400, 700, None)));
        assert!(!browser_window_needs_repair(metrics(1100, 760, Some(680))));
        assert!(!browser_window_needs_repair(metrics(480, 300, Some(240))));

        // App-mode / PWA windows have no toolbar but render real content; they pass the
        // content probe even when narrow or short enough to enter the candidate range.
        assert!(!browser_window_needs_repair(metrics(320, 480, Some(440))));
        assert!(!browser_window_needs_repair(metrics(360, 200, Some(160))));
        assert!(!browser_window_needs_repair(metrics(430, 160, Some(90))));

        // Merely small with no probe evidence is uncertain: leave the window alone.
        assert!(!browser_window_needs_repair(metrics(500, 160, None)));
        assert!(!browser_window_needs_repair(metrics(300, 400, None)));
    }

    #[test]
    fn browser_repair_geometry_is_logical_and_scales_with_dpi() {
        // The original repair was validated on one 4K display only, so low-resolution,
        // non-100% scaling and mixed-DPI layouts were not exercised. Cover 100%, 125%,
        // 150% and 200% explicitly, including a 4K-200% vs 1080p-100% comparison.
        assert_eq!(dip_to_px(1100.0, 96), 1100);
        assert_eq!(dip_to_px(760.0, 96), 760);
        assert_eq!(dip_to_px(1100.0, 120), 1375);
        assert_eq!(dip_to_px(760.0, 120), 950);
        assert_eq!(dip_to_px(1100.0, 144), 1650);
        assert_eq!(dip_to_px(760.0, 144), 1140);
        assert_eq!(dip_to_px(1100.0, 192), 2200);
        assert_eq!(dip_to_px(760.0, 192), 1520);

        for dpi in [96u32, 120, 144, 192] {
            let strip = BrowserWindowMetrics {
                outer_width_px: dip_to_px(645.0, dpi),
                outer_height_px: dip_to_px(88.0, dpi),
                render_content_height_px: Some(0),
                dpi,
            };
            assert!(browser_window_needs_repair(strip), "strip at {dpi} DPI");
            let normal = |w_dip: f32, h_dip: f32| BrowserWindowMetrics {
                outer_width_px: dip_to_px(w_dip, dpi),
                outer_height_px: dip_to_px(h_dip, dpi),
                render_content_height_px: Some(dip_to_px(h_dip - 90.0, dpi)),
                dpi,
            };
            assert!(
                !browser_window_needs_repair(normal(1000.0, 280.0)),
                "1000x280 DIP at {dpi} DPI"
            );
            assert!(
                !browser_window_needs_repair(normal(400.0, 700.0)),
                "400x700 DIP at {dpi} DPI"
            );
            assert!(
                !browser_window_needs_repair(normal(320.0, 480.0)),
                "PWA 320x480 DIP at {dpi} DPI"
            );
        }
        // A physically inherited 645x88 strip stays detectable on a 200% monitor too.
        assert!(browser_window_needs_repair(BrowserWindowMetrics {
            outer_width_px: 645,
            outer_height_px: 88,
            render_content_height_px: Some(0),
            dpi: 192,
        }));

        // On a 4K display at 200%, the old physical 1100x760 constant produced only
        // 550x380 DIP. The logical target must become 2200x1520 physical there, while a
        // 1080p display at 100% keeps 1100x760 physical (1100x760 DIP).
        let uhd_200_work = ScreenRect {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2100,
        };
        let (left, top, width, height) =
            browser_repair_target_rect(uhd_200_work, 192, 128, 200, 1290, 176);
        assert_eq!((width, height), (2200, 1520));
        assert_eq!(
            (left, top),
            (128, 200),
            "origin on the work area is preserved"
        );

        let fhd_100_work = ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1032,
        };
        let (left, top, width, height) =
            browser_repair_target_rect(fhd_100_work, 96, 128, 200, 645, 88);
        assert_eq!((width, height), (1100, 760));
        assert_eq!((left, top), (128, 200));

        // Enlarging near an edge stays inside the work area instead of overflowing it.
        let (left, top, width, height) =
            browser_repair_target_rect(fhd_100_work, 96, 1800, 1000, 645, 88);
        assert_eq!((width, height), (1100, 760));
        assert_eq!((left + width, top + height), (1920, 1032));

        // 150% on 1080p: 1650x1140 physical would overflow the work-area height; cap it.
        let (_, _, width, height) =
            browser_repair_target_rect(fhd_100_work, 144, 100, 100, 645, 88);
        assert_eq!((width, height), (1650, 1032));

        // A wider-than-target broken strip is not narrowed just to fit the default target.
        let (_, _, width, height) =
            browser_repair_target_rect(fhd_100_work, 96, 100, 100, 1500, 88);
        assert_eq!((width, height), (1500, 760));

        // An origin that is not on the work area (lost window) is centered inside it.
        let second_work = ScreenRect {
            left: 1920,
            top: 0,
            right: 3840,
            bottom: 1040,
        };
        let (left, top, width, height) =
            browser_repair_target_rect(second_work, 96, -21333, -21333, 645, 88);
        assert_eq!((width, height), (1100, 760));
        assert_eq!((left, top), (1920 + (1920 - 1100) / 2, (1040 - 760) / 2));
    }

    #[test]
    fn broken_strip_target_window_is_repaired_and_normal_small_windows_are_not() {
        use windows::Win32::UI::HiDpi::{
            DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetThreadDpiAwarenessContext,
        };
        use windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;

        let _test = RESTORE_TEST.lock();
        // Match the app's Per-Monitor v2 context so GetWindowRect/GetDpiForWindow report
        // physical pixels on this host regardless of its scaling.
        let previous_ctx =
            unsafe { SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
        let class = to_wide("STATIC");
        let make_ex =
            |ex_style: WINDOW_EX_STYLE, title: &str, x: i32, y: i32, w: i32, h: i32| -> HWND {
                let title = to_wide(title);
                unsafe {
                    CreateWindowExW(
                        ex_style,
                        PCWSTR(class.as_ptr()),
                        PCWSTR(title.as_ptr()),
                        WS_OVERLAPPEDWINDOW,
                        x,
                        y,
                        w,
                        h,
                        None,
                        None,
                        None,
                        None,
                    )
                    .unwrap()
                }
            };
        let make = |title: &str, x: i32, y: i32, w: i32, h: i32| -> HWND {
            make_ex(WINDOW_EX_STYLE(0), title, x, y, w, h)
        };
        unsafe {
            let strip = make("macdesk strip repair fixture", 200, 160, 645, 88);
            let _ = ShowWindow(strip, SW_SHOWNOACTIVATE);
            assert!(
                !repair_broken_browser_window(hwnd_to_isize(strip), std::process::id(), None),
                "non-browser processes must never have windows repaired"
            );
            let (work, dpi) = repair_monitor_geometry(strip, None);
            let expected_w = dip_to_px(1100.0, dpi).clamp(1, work.width().max(1));
            let expected_h = dip_to_px(760.0, dpi).clamp(1, work.height().max(1));
            assert!(
                repair_broken_browser_hwnd(strip, None),
                "645x88 strip with no render widget must be repaired (dpi {dpi})"
            );
            let mut repaired = RECT::default();
            assert!(GetWindowRect(strip, &mut repaired).is_ok());
            assert_eq!(repaired.right - repaired.left, expected_w);
            assert_eq!(repaired.bottom - repaired.top, expected_h);
            assert!(
                repaired.left >= work.left
                    && repaired.right <= work.right
                    && repaired.top >= work.top
                    && repaired.bottom <= work.bottom,
                "repaired rect must stay inside the work area"
            );
            // Once repaired the outer size is no longer a candidate, so a second focus no-ops.
            assert!(!repair_broken_browser_hwnd(strip, None));
            let _ = DestroyWindow(strip);

            // Normal fixtures are sized in DIP for this monitor too, so the assertion
            // keeps testing the DIP thresholds on 125%/150%/200% hosts.
            for (w_dip, h_dip) in [(1000.0f32, 280.0f32), (400.0, 700.0)] {
                let w = dip_to_px(w_dip, dpi);
                let h = dip_to_px(h_dip, dpi);
                let normal = make("macdesk normal size fixture", 180, 180, w, h);
                let _ = ShowWindow(normal, SW_SHOWNOACTIVATE);
                let mut before = RECT::default();
                assert!(GetWindowRect(normal, &mut before).is_ok());
                assert!(
                    !repair_broken_browser_hwnd(normal, None),
                    "normal {w_dip}x{h_dip} DIP ({w}x{h} px at {dpi} DPI) must not be repaired"
                );
                let mut after = RECT::default();
                assert!(GetWindowRect(normal, &mut after).is_ok());
                assert_eq!(
                    (before.left, before.top, before.right, before.bottom),
                    (after.left, after.top, after.right, after.bottom)
                );
                let _ = DestroyWindow(normal);
            }

            // Render-widget probe path on real child windows: a candidate-sized window with a
            // visible render child tall enough for content is kept, while a zero-height
            // render child marks the collapsed 645x88 strip as broken.
            let render_class = to_wide("Chrome_RenderWidgetHostHWND");
            let module = GetModuleHandleW(None).unwrap();
            unsafe extern "system" fn fixture_proc(
                hwnd: HWND,
                msg: u32,
                wp: WPARAM,
                lp: LPARAM,
            ) -> LRESULT {
                unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
            }
            let wc = WNDCLASSW {
                lpfnWndProc: Some(fixture_proc),
                hInstance: HINSTANCE(module.0),
                lpszClassName: PCWSTR(render_class.as_ptr()),
                ..Default::default()
            };
            assert_ne!(RegisterClassW(&wc), 0);
            let make_with_content = |title: &str, w_dip: f32, h_dip: f32, content_dip: f32| {
                let w = dip_to_px(w_dip, dpi);
                let h = dip_to_px(h_dip, dpi);
                let parent = make(title, 200, 160, w, h);
                let _ = ShowWindow(parent, SW_SHOWNOACTIVATE);
                let child = CreateWindowExW(
                    WINDOW_EX_STYLE(0),
                    PCWSTR(render_class.as_ptr()),
                    PCWSTR::null(),
                    WS_CHILD | windows::Win32::UI::WindowsAndMessaging::WS_VISIBLE,
                    0,
                    0,
                    w.max(1),
                    dip_to_px(content_dip, dpi).max(0),
                    Some(parent),
                    None,
                    None,
                    None,
                )
                .unwrap();
                (parent, child)
            };

            for (w_dip, h_dip, content_dip) in
                [(430.0f32, 160.0f32, 90.0f32), (400.0, 250.0, 170.0)]
            {
                let (parent, child) =
                    make_with_content("macdesk healthy content fixture", w_dip, h_dip, content_dip);
                let mut before = RECT::default();
                assert!(GetWindowRect(parent, &mut before).is_ok());
                assert!(
                    !repair_broken_browser_hwnd(parent, None),
                    "visible render content ({content_dip} DIP) must protect a {w_dip}x{h_dip} DIP window"
                );
                let mut after = RECT::default();
                assert!(GetWindowRect(parent, &mut after).is_ok());
                assert_eq!(
                    (before.left, before.top, before.right, before.bottom),
                    (after.left, after.top, after.right, after.bottom)
                );
                let _ = DestroyWindow(child);
                let _ = DestroyWindow(parent);
            }

            for content_dip in [0.0f32, 20.0] {
                let (parent, child) =
                    make_with_content("macdesk empty content fixture", 645.0, 88.0, content_dip);
                assert!(
                    repair_broken_browser_hwnd(parent, None),
                    "645x88 DIP strip with only {content_dip} DIP render content must be repaired"
                );
                let mut repaired_content = RECT::default();
                assert!(GetWindowRect(parent, &mut repaired_content).is_ok());
                assert!(
                    repaired_content.right - repaired_content.left
                        >= dip_to_px(1100.0, dpi).min(work.width().max(1))
                );
                let _ = DestroyWindow(child);
                let _ = DestroyWindow(parent);
            }

            let tool = make_ex(WS_EX_TOOLWINDOW, "macdesk tool fixture", 220, 180, 645, 88);
            let _ = ShowWindow(tool, SW_SHOWNOACTIVATE);
            assert!(
                !repair_broken_browser_hwnd(tool, None),
                "tool windows must be skipped"
            );
            let _ = DestroyWindow(tool);

            let devtools = make("DevTools - macdesk fixture", 220, 180, 645, 88);
            let _ = ShowWindow(devtools, SW_SHOWNOACTIVATE);
            assert!(
                !repair_broken_browser_hwnd(devtools, None),
                "devtools windows must be skipped"
            );
            let _ = DestroyWindow(devtools);
        }
        unsafe {
            let _ = SetThreadDpiAwarenessContext(previous_ctx);
        }

        assert!(browser_exe_path(
            r"C:\Program Files\Google\Chrome\Application\chrome.exe"
        ));
        assert!(browser_exe_path(
            r"C:\Program Files (x86)\Microsoft\Edge\Application\msedge.exe"
        ));
        assert!(!browser_exe_path(r"C:\Windows\System32\notepad.exe"));
        assert!(browser_window_title_is_devtools(
            "DevTools - localhost:3000"
        ));
        assert!(browser_window_title_is_devtools("开发者工具 - 示例"));
        assert!(!browser_window_title_is_devtools("Homarr - Google Chrome"));
    }

    #[test]
    fn lost_offscreen_window_moves_back_at_comfortable_size() {
        use windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;
        let _test = RESTORE_TEST.lock();
        let (monitor, _) = get_primary_monitor_rects();
        let class = to_wide("STATIC");
        let title = to_wide("macdesk offscreen recovery fixture");
        unsafe {
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                -21333,
                -21333,
                644,
                87,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let id = hwnd_to_isize(hwnd);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(
                hwnd,
                None,
                -21333,
                -21333,
                644,
                87,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            assert!(window_is_entirely_offscreen(id));
            assert!(!window_is_on_monitor(id, monitor));
            assert!(move_window_to_monitor(id, monitor));
            for _ in 0..60 {
                if window_is_on_monitor(id, monitor) {
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
            assert!(
                window_is_on_monitor(id, monitor),
                "lost window did not land on the target monitor"
            );
            let mut wr = RECT::default();
            assert!(GetWindowRect(hwnd, &mut wr).is_ok());
            assert!(wr.right - wr.left >= 600, "recovered width {}", wr.right - wr.left);
            assert!(wr.bottom - wr.top >= 600, "recovered height {}", wr.bottom - wr.top);
            let _ = DestroyWindow(hwnd);
        }
    }

    // Isolate the two foreground fixtures before either test creates a window.
    static RESTORE_TEST: Mutex<()> = Mutex::new(());

    #[test]
    fn queued_activation_skips_hidden_destroyed_and_wrong_owner_windows() {
        use windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;
        let _test = RESTORE_TEST.lock();
        let (monitor, _) = get_primary_monitor_rects();
        let (tx, rx) = std::sync::mpsc::channel();
        for destroy in [false, true] {
            let class = to_wide("STATIC");
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    PCWSTR(class.as_ptr()),
                    PCWSTR::null(),
                    WS_OVERLAPPEDWINDOW,
                    100,
                    100,
                    480,
                    320,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            let id = hwnd_to_isize(hwnd);
            let _ = unsafe { ShowWindow(hwnd, SW_SHOWNOACTIVATE) };
            assert_eq!(
                focus_live_app_window(id, std::process::id() + 1, Some(monitor)),
                None
            );
            let lock = FOCUS_SERIAL.lock();
            let sender = tx.clone();
            focus_window_on_monitor_async(id, Some(monitor), move |outcome| {
                let _ = sender.send(outcome);
            });
            unsafe {
                if destroy {
                    DestroyWindow(hwnd).unwrap();
                } else {
                    let _ = ShowWindow(hwnd, SW_HIDE);
                }
            }
            drop(lock);
            assert_eq!(
                rx.recv_timeout(std::time::Duration::from_secs(3)).unwrap(),
                FocusResult::Unavailable
            );
            if !destroy {
                assert!(!move_window_to_monitor(id, monitor));
                assert!(!force_move_window_to_monitor(id, monitor));
                assert!(!unsafe { IsWindowVisible(hwnd).as_bool() });
                unsafe { DestroyWindow(hwnd).unwrap() };
            }
        }
    }

    #[test]
    fn stage_z_sync_lowers_a_topmost_backdrop_below_its_mounted_windows() {
        use windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;

        let _test = RESTORE_TEST.lock();
        unsafe {
            let class = to_wide("STATIC");
            let make = |x: i32, y: i32| {
                CreateWindowExW(
                    WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
                    PCWSTR(class.as_ptr()),
                    PCWSTR::null(),
                    WS_OVERLAPPEDWINDOW,
                    x,
                    y,
                    260,
                    180,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            let real = make(40, 40);
            let stage = make(100, 100);
            let _ = ShowWindow(real, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(stage, SW_SHOWNOACTIVATE);
            let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE;
            // Put the backdrop on top of its real window on purpose (simulates activating it).
            let _ = SetWindowPos(real, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags);
            let _ = SetWindowPos(real, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
            let _ = SetWindowPos(stage, Some(HWND_NOTOPMOST), 0, 0, 0, 0, flags);
            let _ = SetWindowPos(stage, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
            let is_above = |upper: HWND, lower: HWND| {
                let Ok(mut cur) = GetTopWindow(None) else {
                    return false;
                };
                while !cur.0.is_null() && cur != lower {
                    if cur == upper {
                        return true;
                    }
                    match GetWindow(cur, GW_HWNDNEXT) {
                        Ok(next) => cur = next,
                        Err(_) => break,
                    }
                }
                false
            };
            assert!(is_above(stage, real), "fixture: backdrop must start above real window");

            sync_stage_below_real_windows(hwnd_to_isize(stage), &[hwnd_to_isize(real)]);

            assert!(is_above(real, stage), "backdrop must be lowered behind its mounted window");
            let _ = DestroyWindow(stage);
            let _ = DestroyWindow(real);
        }
    }

    #[test]
    fn stale_hidden_or_transient_topmost_is_not_preserved_by_stage() {
        use windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;

        let _test = RESTORE_TEST.lock();
        unsafe {
            let class = to_wide("STATIC");
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                120,
                120,
                480,
                320,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let id = hwnd_to_isize(hwnd);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            assert!(promote_window_to_topmost(hwnd, false, true));
            assert!(window_has_topmost(hwnd));

            let visible = snapshot_real_window(id).expect("visible fixture snapshot");
            assert!(!visible.was_hidden);
            assert!(
                visible.was_topmost,
                "genuine visible topmost window must be preserved"
            );

            // A hidden topmost flag is stale; neither focus nor a Stage snapshot may preserve it.
            let _ = ShowWindow(hwnd, SW_HIDE);
            assert!(window_has_topmost(hwnd), "fixture must keep topmost while hidden");
            let hidden = snapshot_real_window(id).expect("hidden fixture snapshot");
            assert!(hidden.was_hidden);
            assert!(!hidden.was_topmost);
            clear_stale_hidden_topmost(hwnd);
            assert!(!window_has_topmost(hwnd));

            // A genuinely visible topmost window keeps its flag, unless the flag was only
            // MacDesk's short-lived focus aid.
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            assert!(promote_window_to_topmost(hwnd, false, true));
            set_transient_topmost(id, true);
            assert!(
                !snapshot_real_window(id).unwrap().was_topmost,
                "a transient focus promotion must not become a Stage snapshot's topmost"
            );
            set_transient_topmost(id, false);

            // Even if an old snapshot says topmost, a hidden/iconic restore clears it.
            let stale = RealWindowSnapshot {
                was_iconic: true,
                was_hidden: false,
                was_topmost: true,
                ..visible
            };
            restore_real_window_snapshot(stale);
            assert!(
                !window_has_topmost(hwnd),
                "restoring an iconic window must not leave it above the Dock"
            );
            let _ = DestroyWindow(hwnd);
        }
    }

    #[test]
    fn stage_release_restores_placement_without_showing_a_hidden_client() {
        use windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;

        let _test = RESTORE_TEST.lock();
        unsafe {
            let class = to_wide("STATIC");
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                480,
                320,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let id = hwnd_to_isize(hwnd);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let before = snapshot_real_window(id).unwrap();
            let target = ScreenRect {
                left: 140,
                top: 160,
                right: 480,
                bottom: 390,
            };
            assert_eq!(
                mount_real_window_in_stage(id, target, false, false),
                StageMountOutcome::Mounted
            );
            let mounted = snapshot_real_window(id).unwrap();
            restore_real_window_snapshot(RealWindowSnapshot {
                pid: before.pid + 1,
                ..before
            });
            assert_eq!(snapshot_real_window(id).unwrap(), mounted);
            let _ = ShowWindow(hwnd, SW_HIDE);
            assert_eq!(
                mount_real_window_in_stage(id, target, false, false),
                StageMountOutcome::Deferred
            );
            restore_real_window_snapshot(before);
            let after = snapshot_real_window(id).unwrap();
            let _ = DestroyWindow(hwnd);
            assert!(after.was_hidden);
            assert_eq!(after.normal_rect, before.normal_rect);
            assert_eq!(after.was_topmost, before.was_topmost);
        }
    }

    #[test]
    fn stage_mount_restores_a_minimized_window_instead_of_trusting_the_cached_slot() {
        use windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;

        let _test = RESTORE_TEST.lock();
        unsafe {
            let class = to_wide("STATIC");
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                480,
                320,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let id = hwnd_to_isize(hwnd);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let before = snapshot_real_window(id).unwrap();
            let target = ScreenRect {
                left: 140,
                top: 160,
                right: 480,
                bottom: 390,
            };
            assert_eq!(
                mount_real_window_in_stage(id, target, false, false),
                StageMountOutcome::Mounted
            );

            let _ = ShowWindow(hwnd, SW_MINIMIZE);
            assert!(IsIconic(hwnd).as_bool());
            // A minimized window is still "live" (WS_VISIBLE remains set), which is why
            // trusting the cockpit's cached target rect leaves the focus hero blank.
            assert!(is_live_app_window(id, std::process::id()));
            assert!(!stage_window_is_mounted_in_slot(id, target));

            assert_eq!(
                mount_real_window_in_stage(id, target, false, false),
                StageMountOutcome::Mounted
            );
            assert!(!IsIconic(hwnd).as_bool());

            restore_real_window_snapshot(before);
            let _ = DestroyWindow(hwnd);
        }
    }

    #[test]
    fn window_transitions_guard_scopes_suppression_to_the_target_window() {
        use windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;

        let _test = RESTORE_TEST.lock();
        unsafe {
            let class = to_wide("STATIC");
            let make = |x: i32| {
                CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    PCWSTR(class.as_ptr()),
                    PCWSTR::null(),
                    WS_OVERLAPPEDWINDOW,
                    x,
                    100,
                    360,
                    240,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap()
            };
            let target = make(100);
            let other = make(520);
            let _ = ShowWindow(target, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(other, SW_SHOWNOACTIVATE);

            // `DWMWA_TRANSITIONS_FORCEDISABLED` is write-only on current Windows:
            // `DwmGetWindowAttribute` returns E_INVALIDARG instead of a prior value, so the
            // guard assumes the documented default FALSE and restores FALSE on drop.
            let before = window_transitions_disabled(target);
            assert_ne!(
                before,
                Some(true),
                "a fresh window must not start with transitions forcibly disabled"
            );
            let expected_prior = before.unwrap_or(false);
            {
                let guard = suppress_window_transitions(target);
                assert!(
                    guard.restore.is_some(),
                    "DWM must accept DWMWA_TRANSITIONS_FORCEDISABLED on a real target window"
                );
                assert_eq!(
                    guard.restore,
                    Some(BOOL::from(expected_prior)),
                    "the guard must restore the readable prior value, or FALSE (enabled) if unreadable"
                );
                if let Some(disabled) = window_transitions_disabled(target) {
                    assert!(disabled, "target window transitions must be disabled while held");
                }
                // The attribute is per-window; the guard never receives another HWND.
                assert_eq!(guard.hwnd, target);
            }
            let restored = window_transitions_disabled(target);
            assert_ne!(
                restored,
                Some(true),
                "guard drop must restore the target window's transitions"
            );
            assert!(
                set_window_transitions_disabled(target, false),
                "the restore call used by Drop must succeed on a live target window"
            );

            // The session-wide minimize/maximize animation preference must stay untouched
            // throughout a guarded placement and its drop.
            fn min_animate() -> i32 {
                use windows::Win32::UI::WindowsAndMessaging::{
                    ANIMATIONINFO, SPI_GETANIMATION, SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS,
                };
                let mut info = ANIMATIONINFO {
                    cbSize: std::mem::size_of::<ANIMATIONINFO>() as u32,
                    iMinAnimate: 0,
                };
                assert!(
                    unsafe {
                        SystemParametersInfoW(
                            SPI_GETANIMATION,
                            info.cbSize,
                            Some(&mut info as *mut ANIMATIONINFO as *mut _),
                            SYSTEM_PARAMETERS_INFO_UPDATE_FLAGS(0),
                        )
                    }
                    .is_ok()
                );
                info.iMinAnimate
            }
            let before = min_animate();
            {
                let _guard = suppress_window_transitions(target);
                assert_eq!(
                    min_animate(),
                    before,
                    "per-window transition suppression must not alter the global preference"
                );
            }
            assert_eq!(
                min_animate(),
                before,
                "guard drop must not alter the global animation preference"
            );

            let _ = DestroyWindow(other);
            let _ = DestroyWindow(target);
        }
    }

    #[test]
    fn window_transitions_attribute_can_be_set_and_cleared_on_a_real_window() {
        use windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;

        let _test = RESTORE_TEST.lock();
        unsafe {
            let class = to_wide("STATIC");
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                360,
                240,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            assert!(set_window_transitions_disabled(hwnd, true));
            if let Some(disabled) = window_transitions_disabled(hwnd) {
                assert!(disabled);
            }
            assert!(set_window_transitions_disabled(hwnd, false));
            if let Some(disabled) = window_transitions_disabled(hwnd) {
                assert!(!disabled);
            }
            let _ = DestroyWindow(hwnd);
        }
    }

    #[test]
    fn stage_mounts_a_maximized_window_directly_into_the_target_without_staying_zoomed() {
        use windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;

        let _test = RESTORE_TEST.lock();
        unsafe {
            let class = to_wide("STATIC");
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                120,
                120,
                520,
                360,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let id = hwnd_to_isize(hwnd);
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(hwnd, SW_MAXIMIZE);
            assert!(IsZoomed(hwnd).as_bool(), "fixture must start maximized");
            let before = snapshot_real_window(id).unwrap();
            let target = ScreenRect {
                left: 220,
                top: 180,
                right: 820,
                bottom: 560,
            };
            assert_eq!(
                mount_real_window_in_stage(id, target, false, false),
                StageMountOutcome::Mounted
            );
            assert!(!IsZoomed(hwnd).as_bool(), "mounted hero must not stay maximized");
            let mut wr = RECT::default();
            let _ = GetWindowRect(hwnd, &mut wr);
            // `GetWindowRect` is the outer window rect. The mount subtracts DWM's
            // invisible resize-border padding (clamped to 0..=16 px per side) from the
            // requested visible slot, so the outer rect sits up to 16 px outside the
            // target on every side. A bare STATIC fixture reports different padding
            // depending on the DWM/DPI/animation state (observed 0..8 px right/bottom on
            // another machine, 0..16 px left/top here), so do not require the outer rect
            // to equal the target exactly; only assert that it stays inside the padding
            // envelope and is nowhere near the old maximized rect.
            assert!(
                wr.left <= target.left && wr.left >= target.left - 16,
                "left {} outside [{}, {}]",
                wr.left,
                target.left - 16,
                target.left
            );
            assert!(
                wr.top <= target.top && wr.top >= target.top - 16,
                "top {} outside [{}, {}]",
                wr.top,
                target.top - 16,
                target.top
            );
            assert!(
                wr.right >= target.right && wr.right <= target.right + 16,
                "right {} outside [{}, {}]",
                wr.right,
                target.right,
                target.right + 16
            );
            assert!(
                wr.bottom >= target.bottom && wr.bottom <= target.bottom + 16,
                "bottom {} outside [{}, {}]",
                wr.bottom,
                target.bottom,
                target.bottom + 16
            );
            restore_real_window_snapshot(before);
            let _ = DestroyWindow(hwnd);
        }
    }

    #[test]
    fn promote_window_to_topmost_is_confirmed_by_extended_style_readback() {
        use windows::Win32::UI::WindowsAndMessaging::WS_OVERLAPPEDWINDOW;

        let _test = RESTORE_TEST.lock();
        unsafe {
            let class = to_wide("STATIC");
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                480,
                320,
                None,
                None,
                None,
                None,
            )
            .unwrap();
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
            let _ = SetWindowPos(
                hwnd,
                Some(HWND_NOTOPMOST),
                0,
                0,
                0,
                0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            assert!(!window_has_topmost(hwnd));
            assert!(promote_window_to_topmost(hwnd, true, true));
            assert!(window_has_topmost(hwnd), "promotion must be verified, not assumed from BOOL");
            let _ = DestroyWindow(hwnd);
        }
    }

    #[test]
    fn restoring_minimized_windows_preserves_native_maximized_state() {
        check_native_restore(false);
    }

    #[test]
    fn foreground_handoff_preserves_maximize_state_across_window_threads() {
        check_native_restore(true);
    }

    fn check_native_restore(background: bool) {
        use std::sync::mpsc::{sync_channel, TryRecvError};
        use std::time::{Duration, Instant};
        use windows::Win32::UI::WindowsAndMessaging::{
            PeekMessageW, PM_REMOVE, WS_OVERLAPPEDWINDOW,
        };

        let _test = RESTORE_TEST
            .try_lock_for(Duration::from_secs(10))
            .expect("previous restore fixture did not finish");
        unsafe {
            let class = to_wide("STATIC");
            let title = to_wide("MacDesk restore regression fixture");
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                480,
                320,
                None,
                None,
                None,
                None,
            )
            .expect("create native regression window");
            struct WindowGuard(HWND);
            impl Drop for WindowGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = DestroyWindow(self.0);
                    }
                }
            }
            let _guard = WindowGuard(hwnd);
            for maximized in [false, true] {
                let _ = ShowWindow(
                    hwnd,
                    if maximized {
                        SW_SHOWMAXIMIZED
                    } else {
                        SW_SHOWNOACTIVATE
                    },
                );
                assert_eq!(IsZoomed(hwnd).as_bool(), maximized);
                let _ = ShowWindow(hwnd, SW_MINIMIZE);
                assert!(IsIconic(hwnd).as_bool());
                assert!(is_live_app_window(hwnd_to_isize(hwnd), std::process::id()));

                let started = Instant::now();
                let (sender, receiver) = sync_channel(1);
                if background {
                    focus_window_async(hwnd_to_isize(hwnd), move |result| {
                        let _ = sender.send(result == FocusResult::Requested);
                    });
                } else {
                    sender.send(focus_window(hwnd_to_isize(hwnd))).unwrap();
                }

                // The handoff can need our message pump before the worker returns.
                // Bound each batch so a busy queue cannot starve the timeout.
                let mut finished = false;
                loop {
                    assert!(
                        started.elapsed() < Duration::from_secs(2),
                        "restore timed out (background={background}, maximized={maximized}, finished={finished})"
                    );
                    let mut msg = MSG::default();
                    for _ in 0..32 {
                        if !PeekMessageW(&mut msg, Some(hwnd), 0, 0, PM_REMOVE).as_bool() {
                            break;
                        }
                        let _ = DispatchMessageW(&msg);
                    }
                    if !finished {
                        match receiver.try_recv() {
                            Ok(ok) => {
                                assert!(ok, "unexpected elevation failure");
                                finished = true;
                            }
                            Err(TryRecvError::Empty) => {}
                            Err(TryRecvError::Disconnected) => panic!("activation worker exited"),
                        }
                    }
                    if finished && !IsIconic(hwnd).as_bool() && IsZoomed(hwnd).as_bool() == maximized {
                        break;
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
            }
        }
    }

    #[test]
    fn dock_activations_use_one_worker_and_complete_in_order() {
        let (tx, rx) = std::sync::mpsc::channel();
        for i in 0..32 {
            let sender = tx.clone();
            focus_window_async(0, move |ok| {
                let _ = sender.send((i, ok, std::thread::current().id()));
            });
        }
        drop(tx);
        let mut worker = None;
        for i in 0..32 {
            let (index, ok, id) = rx
                .recv_timeout(std::time::Duration::from_secs(5))
                .unwrap();
            assert_eq!(ok, FocusResult::Unavailable);
            assert_eq!(index, i);
            assert_eq!(id, *worker.get_or_insert(id));
            assert_ne!(id, std::thread::current().id());
        }
    }

    #[test]
    fn synchronous_focus_does_not_wait_for_an_in_flight_activation() {
        use std::time::Duration;

        // A null HWND exercises the lock path without changing the foreground.
        let timeout = Duration::from_secs(2);
        let _guard = FOCUS_SERIAL.try_lock_for(timeout).expect("busy focus lock");
        let (sender, receiver) = std::sync::mpsc::sync_channel(1);
        std::thread::spawn(move || {
            let _ = sender.send(focus_window(0));
        });
        assert!(receiver.recv_timeout(timeout).expect("focus waited on a worker"));
    }

    #[test]
    fn hud_overlay_filter_blocks_gamepp_and_rtss_without_blocking_normal_apps() {
        // GamePP HUD & dedicated monitor helpers must be suppressed from Dock
        assert!(is_known_hud_overlay_window(
            r"C:\Program Files\GamePP\GamePP64.exe",
            "GamePPOverlayWnd",
            "游戏加加 桌面监控",
            true,
        ));
        assert!(is_known_hud_overlay_window(
            r"C:\Program Files\GamePP\GamePPHUD.exe",
            "MainWnd",
            "FPS",
            false,
        ));
        assert!(is_known_hud_overlay_window(
            r"C:\Program Files (x86)\RivaTuner Statistics Server\RTSS.exe",
            "RTSSWnd",
            "RivaTuner",
            false,
        ));
        // Normal user apps must NEVER be suppressed
        assert!(!is_known_hud_overlay_window(
            r"C:\Program Files\Google\Chrome\Application\chrome.exe",
            "Chrome_WidgetWin_1",
            "GitHub - Google Chrome",
            false,
        ));
        assert!(!is_known_hud_overlay_window(
            r"C:\Program Files\GamePP\GamePP64.exe",
            "StandardFrame",
            "游戏加加",
            false,
        ));
    }

    #[test]
    fn taskbar_transition_preserves_os_autohide_and_resyncs_explorer() {
        // 1. OS auto-hide ON + normal mode (preserving): NEVER clears ABS_AUTOHIDE and NEVER touches healthy window
        let p = plan_taskbar_transition("normal", false, true, false);
        assert!(!p.restore_windows);
        assert_eq!(p.autohide_action, TaskbarAutoHideAction::LeaveUnchanged);

        // 2. Restoring from MacDesk "hidden" -> "normal" while OS auto-hide ON: un-clips AND resyncs Explorer!
        let p = plan_taskbar_transition("normal", true, true, false);
        assert!(p.restore_windows);
        assert_eq!(p.autohide_action, TaskbarAutoHideAction::ResyncEnabled);

        // 3. Restoring from MacDesk "hidden" -> "autohide" while OS auto-hide already ON: resyncs Explorer!
        let p = plan_taskbar_transition("autohide", true, true, false);
        assert!(p.restore_windows);
        assert_eq!(p.autohide_action, TaskbarAutoHideAction::ResyncEnabled);

        // 4. Already-healthy OS auto-hide + switching to "autohide": no SetWindowRgn/SW_SHOW interference!
        let p = plan_taskbar_transition("autohide", false, true, false);
        assert!(!p.restore_windows);
        assert_eq!(p.autohide_action, TaskbarAutoHideAction::LeaveUnchanged);

        // 5. Explicit switch from MacDesk "autohide" -> "normal": disables ABS_AUTOHIDE cleanly
        let p = plan_taskbar_transition("normal", false, true, true);
        assert!(!p.restore_windows);
        assert_eq!(p.autohide_action, TaskbarAutoHideAction::DisableIfOn);
    }

    #[test]
    fn visible_window_with_an_empty_region_needs_taskbar_restoration() {
        unsafe {
            let class = to_wide("STATIC");
            let window = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW, PCWSTR(class.as_ptr()), PCWSTR::null(),
                WS_POPUP | windows::Win32::UI::WindowsAndMessaging::WS_VISIBLE,
                0, 0, 50, 50, None, None, None, None,
            ).expect("create taskbar region fixture");
            let healthy = !window_region_is_empty(window);
            let empty = CreateRectRgn(0, 0, 0, 0);
            let set = SetWindowRgn(window, Some(empty), false);
            if set == 0 {
                let _ = DeleteObject(empty.into());
            }
            let visible = IsWindowVisible(window).as_bool();
            let clipped = window_region_is_empty(window);
            let _ = DestroyWindow(window);
            assert!(healthy && set != 0 && visible && clipped);
            assert!(plan_taskbar_transition("normal", clipped, false, false).restore_windows);
        }
    }

    #[test]
    fn bottom_taskbar_lift_detects_visible_bottom_bar_only() {
        // Win10 1080p bottom bar (40px)
        assert_eq!(compute_bottom_taskbar_lift_px(1080, 1040, 1080, true, false), 40);
        // Win11 4K 200% DPI bottom bar (96px)
        assert_eq!(compute_bottom_taskbar_lift_px(2160, 2064, 2160, true, false), 96);
        // Auto-hide or hidden taskbar -> zero lift
        assert_eq!(compute_bottom_taskbar_lift_px(1080, 1040, 1080, true, true), 0);
        assert_eq!(compute_bottom_taskbar_lift_px(1080, 1040, 1080, false, false), 0);
        // Top-docked taskbar -> zero bottom lift
        assert_eq!(compute_bottom_taskbar_lift_px(1080, 0, 40, true, false), 0);
    }

    #[test]
    fn wechat_and_qq_main_classes_and_tray_groups_are_recognized() {
        assert!(is_known_main_app_class("WeChatMainWndForPC"));
        assert!(is_known_main_app_class("mmui::MainWindow"));
        assert!(is_known_main_app_class("Qt51514QWindowIcon"));
        assert!(is_known_main_app_class("Chrome_WidgetWin_1"));
        assert!(is_known_main_app_class("TXGuiFoundation"));
        assert!(!is_known_main_app_class("GamePPOverlayWnd"));

        assert_eq!(
            tray_chat_group_for_exe_path(r"D:\Tencent\Weixin\Weixin.exe"),
            Some("wechat")
        );
        assert_eq!(
            tray_chat_group_for_exe_path(r"C:\Program Files\Tencent\WeChat\WeChat.exe"),
            Some("wechat")
        );
        assert_eq!(
            tray_chat_group_for_exe_path(r"D:\qq\QQ.exe"),
            Some("qq")
        );
        // Must NOT match sub-helpers like WeChatAppEx / QQEX
        assert_eq!(
            tray_chat_group_for_exe_path(r"D:\Tencent\WeChat\WeChatAppEx.exe"),
            None
        );
        assert_eq!(
            tray_chat_group_for_exe_path(r"D:\qq\QQEX.exe"),
            None
        );

        // Stage Wall top-bar wake icons follow v1.7.2's chat application scope.
        assert_eq!(
            stage_tray_wake_chat(r"D:\Tencent\Weixin\Weixin.exe"),
            Some(("wechat", "微信"))
        );
        assert_eq!(
            stage_tray_wake_chat(r"C:\Program Files\Tencent\WeChat\WeChat.exe"),
            Some(("wechat", "微信"))
        );
        assert_eq!(
            stage_tray_wake_chat(r"D:\qq\QQ.exe"),
            Some(("qq", "QQ"))
        );
        assert_eq!(
            stage_tray_wake_chat(r"C:\Apps\Discord.exe"),
            Some(("discord", "Discord"))
        );
        for (exe, group, name) in [
            (
                r"C:\Apps\DiscordDevelopment.exe",
                "discorddevelopment",
                "Discord Development",
            ),
            (r"C:\Apps\DiscordPTB.exe", "discordptb", "Discord PTB"),
            (
                r"C:\Apps\DiscordCanary.exe",
                "discordcanary",
                "Discord Canary",
            ),
        ] {
            assert_eq!(tray_chat_group_for_exe_path(exe), Some(group));
            assert_eq!(stage_tray_wake_chat(exe), Some((group, name)));
            assert_eq!(
                stage_tray_wake_rank(group),
                stage_tray_wake_rank("discord"),
                "all Discord channels must share the same wake-icon rank"
            );
        }
        assert_eq!(
            stage_tray_wake_chat(r"D:\Telegram\Telegram.exe"),
            Some(("telegram", "Telegram"))
        );
        assert_eq!(stage_tray_wake_chat(r"D:\qq\TIM.exe"), Some(("tim", "TIM")));
        assert_eq!(
            stage_tray_wake_chat(r"C:\Apps\DingTalk.exe"),
            Some(("dingtalk", "钉钉"))
        );
        assert_eq!(
            stage_tray_wake_chat(r"C:\Apps\Feishu.exe"),
            Some(("feishu", "飞书"))
        );
        assert_eq!(
            stage_tray_wake_chat(r"C:\Apps\WXWork.exe"),
            Some(("wxwork", "企业微信"))
        );
        assert_eq!(
            stage_tray_wake_chat(r"C:\Apps\Slack.exe"),
            Some(("slack", "Slack"))
        );
        assert_eq!(stage_tray_wake_chat(r"C:\Apps\Steam.exe"), None);
        assert!(stage_tray_wake_rank("wechat") < stage_tray_wake_rank("qq"));
        assert!(stage_tray_wake_rank("qq") < stage_tray_wake_rank("discord"));
        assert_eq!(stage_tray_wake_rank("steam"), u8::MAX);
    }

    #[test]
    fn stage_slot_confinement_allows_in_box_movement_and_clamps_overflow() {
        let slot = ScreenRect {
            left: 24,
            top: 140,
            right: 1320,
            bottom: 1050,
        };
        // Smaller window moved strictly inside slot -> stays untouched!
        let inside = ScreenRect {
            left: 100,
            top: 200,
            right: 900,
            bottom: 800,
        };
        assert!(!rect_escapes_slot(inside, slot, 2));
        assert_eq!(clamp_rect_inside_slot(inside, slot), inside);

        // Dragged past right & top edge -> pulled cleanly flush back inside slot preserving size!
        let dragged_out = ScreenRect {
            left: 900,
            top: 40,
            right: 1700,
            bottom: 640,
        };
        assert!(rect_escapes_slot(dragged_out, slot, 2));
        let c1 = clamp_rect_inside_slot(dragged_out, slot);
        assert_eq!(c1.width(), 800);
        assert_eq!(c1.height(), 600);
        assert_eq!(c1.right, slot.right);
        assert_eq!(c1.top, slot.top);

        // Maximized / stretched larger than slot -> clamped strictly to slot dimensions!
        let oversized = ScreenRect {
            left: 0,
            top: 0,
            right: 1920,
            bottom: 1080,
        };
        assert!(rect_escapes_slot(oversized, slot, 2));
        assert_eq!(clamp_rect_inside_slot(oversized, slot), slot);
    }

    #[test]
    fn removing_one_confined_slot_keeps_other_cockpit_slots_intact() {
        let a = ScreenRect { left: 0, top: 0, right: 800, bottom: 600 };
        let b = ScreenRect { left: 1600, top: 0, right: 2400, bottom: 600 };
        let mut st = StageConfinementState {
            slots: HashMap::new(),
            owners: HashMap::new(),
            in_movesize: HashSet::new(),
            last_enforced: HashMap::new(),
        };
        st.owners.insert(0, HashMap::from([(11, a)]));
        st.owners.insert(7, HashMap::from([(22, b)]));
        rebuild_stage_confined_slots(&mut st);
        assert_eq!(st.slots.len(), 2);

        remove_stage_slot_from_state(&mut st, 22);
        assert_eq!(st.slots.get(&11), Some(&a));
        assert!(!st.slots.contains_key(&22));
        assert!(st.owners.contains_key(&0));
        assert!(!st.owners.contains_key(&7));

        st.owners.clear();
        rebuild_stage_confined_slots(&mut st);
    }

    #[test]
    #[ignore = "requires two displays"]
    fn cross_display_drag_end_releases_slot_instead_of_clamping() -> anyhow::Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SetWindowPos, ShowWindow, SWP_NOACTIVATE,
            SWP_NOZORDER, SW_SHOWNOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
        };
        let (primary, _) = get_primary_monitor_rects();
        let Some((secondary, _)) = secondary_monitor_rects(false, false)
            .into_iter()
            .find(|(rect, _)| *rect != primary)
        else {
            return Ok(());
        };
        let hwnd = unsafe {
            CreateWindowExW(
                WS_EX_TOOLWINDOW,
                windows::core::w!("STATIC"),
                windows::core::w!("Stage confinement fixture"),
                WS_POPUP,
                secondary.left + 100,
                secondary.top + 200,
                500,
                360,
                None,
                None,
                None,
                None,
            )?
        };
        let id = hwnd.0 as isize;
        unsafe {
            let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        }

        // Unmounted windows are tracked while in the native move/size loop too.
        unsafe {
            desktop_winevent_proc(
                HWINEVENTHOOK::default(),
                EVENT_SYSTEM_MOVESIZESTART,
                hwnd,
                0,
                0,
                0,
                0,
            );
        }
        assert!(stage_window_in_user_movesize(id));

        let slot = ScreenRect {
            left: secondary.left + 100,
            top: secondary.top + 200,
            right: secondary.left + 600,
            bottom: secondary.top + 560,
        };
        set_stage_confined_slots(999, &HashMap::from([(id, slot)]));
        // User drops the mounted window on the primary display.
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                primary.left + 200,
                primary.top + 200,
                500,
                360,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
            desktop_winevent_proc(
                HWINEVENTHOOK::default(),
                EVENT_SYSTEM_MOVESIZEEND,
                hwnd,
                0,
                0,
                0,
                0,
            );
        }
        assert!(!stage_window_in_user_movesize(id));
        assert!(
            !stage_confinement().lock().slots.contains_key(&id),
            "cross-display drop must release the source slot"
        );
        let after = get_window_screen_rect(id).expect("fixture rect");
        assert!(
            after.left >= primary.left && after.right <= primary.right,
            "window must stay on its drop display instead of snapping back to the secondary slot"
        );

        // Same-display overflow still clamps into the golden slot.
        let slot = ScreenRect {
            left: primary.left + 100,
            top: primary.top + 200,
            right: primary.left + 600,
            bottom: primary.top + 560,
        };
        set_stage_confined_slots(999, &HashMap::from([(id, slot)]));
        unsafe {
            SetWindowPos(
                hwnd,
                None,
                primary.left + 450,
                primary.top + 380,
                500,
                360,
                SWP_NOZORDER | SWP_NOACTIVATE,
            )?;
            desktop_winevent_proc(
                HWINEVENTHOOK::default(),
                EVENT_SYSTEM_MOVESIZEEND,
                hwnd,
                0,
                0,
                0,
                0,
            );
        }
        let after = get_window_screen_rect(id).expect("fixture rect");
        assert!(after.right <= slot.right + 4 && after.bottom <= slot.bottom + 4);

        clear_stage_confined_slots(999);
        unsafe {
            let _ = DestroyWindow(hwnd);
        }
        Ok(())
    }

    #[test]
    fn async_stage_reposition_returns_before_a_busy_target_pumps() -> anyhow::Result<()> {
        use windows::Win32::UI::WindowsAndMessaging::{PeekMessageW, PM_REMOVE};

        let (hwnd_tx, hwnd_rx) = std::sync::mpsc::channel::<isize>();
        let (rect_tx, rect_rx) = std::sync::mpsc::channel::<Option<ScreenRect>>();
        let worker = std::thread::spawn(move || {
            unsafe {
                let hwnd = CreateWindowExW(
                    WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                    windows::core::w!("STATIC"),
                    windows::core::w!("async stage fixture"),
                    WS_POPUP,
                    20,
                    20,
                    320,
                    200,
                    None,
                    None,
                    None,
                    None,
                )
                .unwrap();
                let id = hwnd.0 as isize;
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                hwnd_tx.send(id).ok();
                // This target thread is busy for 350 ms. A synchronous SetWindowPos from the
                // caller would block for that whole time; the async Stage path must return now.
                std::thread::sleep(std::time::Duration::from_millis(350));
                let mut msg = MSG::default();
                let deadline = std::time::Instant::now() + std::time::Duration::from_millis(500);
                while std::time::Instant::now() < deadline {
                    while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                        let _ = TranslateMessage(&msg);
                        DispatchMessageW(&msg);
                    }
                    std::thread::sleep(std::time::Duration::from_millis(5));
                }
                let mut r = RECT::default();
                let _ = GetWindowRect(hwnd, &mut r);
                rect_tx
                    .send(Some(ScreenRect {
                        left: r.left,
                        top: r.top,
                        right: r.right,
                        bottom: r.bottom,
                    }))
                    .ok();
                let _ = DestroyWindow(hwnd);
            }
        });

        let id = hwnd_rx.recv_timeout(std::time::Duration::from_secs(2))?;
        let insets = stage_window_frame_insets(id);
        let target = ScreenRect {
            left: 500,
            top: 400,
            right: 900,
            bottom: 700,
        };
        let started = std::time::Instant::now();
        assert!(reposition_mounted_window_in_stage(id, target, insets));
        let elapsed = started.elapsed();
        assert!(
            elapsed < std::time::Duration::from_millis(200),
            "async reposition blocked the caller for {elapsed:?}"
        );

        let final_rect = rect_rx
            .recv_timeout(std::time::Duration::from_secs(2))
            .map_err(|_| anyhow::anyhow!("timed out waiting for the fixture rect"))?
            .ok_or_else(|| anyhow::anyhow!("fixture sent no rect"))?;
        worker
            .join()
            .map_err(|_| anyhow::anyhow!("async stage fixture thread panicked"))?;
        let (pl, pt, pr, pb) = insets;
        let expected = ScreenRect {
            left: target.left - pl,
            top: target.top - pt,
            right: target.right + pr,
            bottom: target.bottom + pb,
        };
        assert_eq!(final_rect, expected);
        Ok(())
    }
}
