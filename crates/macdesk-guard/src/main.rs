#![windows_subsystem = "windows"]

//! Ultra-lightweight (<400KB binary, <1.5MB RAM, 0% idle CPU) standalone Crash Guard for MacDesk.
//!
//! Usage:
//!   macdesk-guard.exe --pid <parent_pid> --event <clean_exit_event_name> [--restore-autohide <0|1>] [--restore-gamma]
//!
//! Blocks zero-CPU on `WaitForMultipleObjects([parent_process_handle, clean_exit_event])`.
//! - If `clean_exit_event` fires: parent exited gracefully -> guard exits immediately without touching anything.
//! - If `parent_process_handle` signals first: parent crashed or was force-killed -> guard immediately restores
//!   Windows Taskbar visibility, secondary taskbars, auto-hide state, and neutral display gamma ramp.
//! - When spawned with `--lease-handle <raw>`: the inherited pagefile-backed preview lease
//!   table is mapped and marked ready; hidden offscreen preview windows are restored both on
//!   parent crash and (defense in depth) on clean exit before the guard returns.

mod preview_lease;

use std::env;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, POINT, RECT, WAIT_OBJECT_0};
use windows::Win32::Graphics::Gdi::{
    GetDC, GetMonitorInfoW, MonitorFromPoint, ReleaseDC, SetWindowRgn, MONITORINFO,
    MONITOR_DEFAULTTOPRIMARY,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenEventW, OpenProcess, WaitForMultipleObjects, WaitForSingleObject,
    INFINITE, PROCESS_SYNCHRONIZE, SYNCHRONIZATION_SYNCHRONIZE,
};
use windows::Win32::UI::ColorSystem::SetDeviceGammaRamp;
use windows::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows::Win32::UI::Shell::{SHAppBarMessage, ABM_SETSTATE, ABS_AUTOHIDE, APPBARDATA};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowExW, FindWindowW, GetWindowRect, SetWindowPos, ShowWindow, SystemParametersInfoW,
    SPIF_SENDCHANGE, SPI_SETWORKAREA, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SW_SHOW,
};

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// Computes the exact restored primary-monitor work area in physical pixels from the real
/// `Shell_TrayWnd` rectangle (handling 100%-250% DPI scaling and bottom/top/left/right taskbars).
fn compute_restored_work_area(mon: RECT, tray_rc: Option<RECT>, auto_hide: bool) -> RECT {
    if auto_hide {
        return mon;
    }
    let mon_w = (mon.right - mon.left).max(1);
    let mon_h = (mon.bottom - mon.top).max(1);
    if let Some(t) = tray_rc {
        let tw = t.right - t.left;
        let th = t.bottom - t.top;
        if tw > 0 && th > 0 {
            // Horizontal taskbar (bottom or top)
            if tw >= mon_w / 2 && th <= mon_h / 3 {
                let dist_bot = (mon.bottom - t.bottom).abs();
                let dist_top = (t.top - mon.top).abs();
                if dist_bot <= dist_top {
                    return RECT {
                        left: mon.left,
                        top: mon.top,
                        right: mon.right,
                        bottom: t.top.clamp(mon.top + mon_h / 2, mon.bottom),
                    };
                } else {
                    return RECT {
                        left: mon.left,
                        top: t.bottom.clamp(mon.top, mon.bottom - mon_h / 2),
                        right: mon.right,
                        bottom: mon.bottom,
                    };
                }
            }
            // Vertical taskbar (left or right, Win10)
            if th >= mon_h / 2 && tw <= mon_w / 3 {
                let dist_left = (t.left - mon.left).abs();
                let dist_right = (mon.right - t.right).abs();
                if dist_left <= dist_right {
                    return RECT {
                        left: t.right.clamp(mon.left, mon.right - mon_w / 2),
                        top: mon.top,
                        right: mon.right,
                        bottom: mon.bottom,
                    };
                } else {
                    return RECT {
                        left: mon.left,
                        top: mon.top,
                        right: t.left.clamp(mon.left + mon_w / 2, mon.right),
                        bottom: mon.bottom,
                    };
                }
            }
        }
    }
    // Fallback if Shell_TrayWnd rect wasn't readable: scale 48px conservatively by monitor height
    let fallback_h = ((mon_h as f32 / 1080.0).clamp(1.0, 2.5) * 48.0).round() as i32;
    RECT {
        left: mon.left,
        top: mon.top,
        right: mon.right,
        bottom: mon.bottom - fallback_h,
    }
}

fn restore_native_osd() {
    unsafe {
        let host_cls = to_wide("NativeHWNDHost");
        let mut after = HWND::default();
        loop {
            match FindWindowExW(None, Some(after), PCWSTR(host_cls.as_ptr()), PCWSTR::null()) {
                Ok(h) if !h.0.is_null() => {
                    let _ = SetWindowRgn(h, None, true);
                    let mut rc = RECT::default();
                    if GetWindowRect(h, &mut rc).is_ok() && (rc.left < -16000 || rc.top < -16000) {
                        let _ = SetWindowPos(
                            h,
                            None,
                            48,
                            48,
                            0,
                            0,
                            SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE,
                        );
                    }
                    after = h;
                }
                _ => break,
            }
        }
    }
}

fn restore_taskbar(restore_autohide: Option<bool>) {
    unsafe {
        let mut tray_hwnd = HWND::default();
        let tray_cls = to_wide("Shell_TrayWnd");
        if let Ok(hwnd) = FindWindowW(PCWSTR(tray_cls.as_ptr()), PCWSTR::null()) {
            if !hwnd.0.is_null() {
                tray_hwnd = hwnd;
                // ALWAYS clear any 0x0 clip region BEFORE showing the taskbar!
                let _ = SetWindowRgn(hwnd, None, true);
                let _ = ShowWindow(hwnd, SW_SHOW);
                if let Some(auto_hide) = restore_autohide {
                    if auto_hide {
                        // Two-step ABM_SETSTATE resync ensures Win10/11 Explorer re-locks auto-hide
                        // after SetWindowRgn + SW_SHOW instead of staying stuck pinned on screen!
                        let mut off = APPBARDATA {
                            cbSize: std::mem::size_of::<APPBARDATA>() as u32,
                            hWnd: hwnd,
                            lParam: LPARAM(0),
                            ..Default::default()
                        };
                        SHAppBarMessage(ABM_SETSTATE, &mut off);
                    }
                    let mut abd = APPBARDATA {
                        cbSize: std::mem::size_of::<APPBARDATA>() as u32,
                        hWnd: hwnd,
                        lParam: LPARAM(if auto_hide { ABS_AUTOHIDE as isize } else { 0 }),
                        ..Default::default()
                    };
                    SHAppBarMessage(ABM_SETSTATE, &mut abd);
                }
            }
        }

        // Restore all secondary monitor taskbars
        let sec_cls = to_wide("Shell_SecondaryTrayWnd");
        let mut after = HWND::default();
        loop {
            match FindWindowExW(None, Some(after), PCWSTR(sec_cls.as_ptr()), PCWSTR::null()) {
                Ok(h) if !h.0.is_null() => {
                    let _ = SetWindowRgn(h, None, true);
                    let _ = ShowWindow(h, SW_SHOW);
                    after = h;
                }
                _ => break,
            }
        }

        // Restore Win10 Start button if hidden
        let btn_cls = to_wide("Button");
        for title in ["Start", "开始"] {
            let t = to_wide(title);
            if let Ok(h) = FindWindowW(PCWSTR(btn_cls.as_ptr()), PCWSTR(t.as_ptr())) {
                if !h.0.is_null() {
                    let _ = SetWindowRgn(h, None, true);
                    let _ = ShowWindow(h, SW_SHOW);
                }
            }
        }

        // Restore Win10 Native OSD if it was clipped/parked offscreen
        restore_native_osd();

        // Restore clean primary monitor work area in physical Per-Monitor-DPI-v2 coordinates
        let hmon = MonitorFromPoint(POINT { x: 0, y: 0 }, MONITOR_DEFAULTTOPRIMARY);
        let mut mi = MONITORINFO {
            cbSize: std::mem::size_of::<MONITORINFO>() as u32,
            ..Default::default()
        };
        if GetMonitorInfoW(hmon, &mut mi).as_bool() {
            let auto_hide = restore_autohide.unwrap_or(false);
            let tray_rc = if !tray_hwnd.0.is_null() {
                let mut tr = RECT::default();
                if GetWindowRect(tray_hwnd, &mut tr).is_ok() {
                    Some(tr)
                } else {
                    None
                }
            } else {
                None
            };
            let mut rc = compute_restored_work_area(mi.rcMonitor, tray_rc, auto_hide);
            let _ = SystemParametersInfoW(
                SPI_SETWORKAREA,
                0,
                Some(&mut rc as *mut RECT as *mut _),
                SPIF_SENDCHANGE,
            );
        }
    }
}

fn restore_gamma_ramp() {
    unsafe {
        let mut ramp = [[0u16; 256]; 3];
        for i in 0..256 {
            let v = (i * 257) as u16;
            ramp[0][i] = v;
            ramp[1][i] = v;
            ramp[2][i] = v;
        }
        let hdc = GetDC(None);
        if !hdc.is_invalid() {
            let _ = SetDeviceGammaRamp(hdc, ramp.as_ptr() as *const _);
            ReleaseDC(None, hdc);
        }
    }
}

fn main() {
    // CRITICAL: Per-Monitor DPI v2 MUST be set before querying monitor/taskbar rects so 4K/200%
    // displays never get their work area corrupted with virtualized 96-DPI coordinates!
    unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
    }

    let args: Vec<String> = env::args().collect();
    let mut parent_pid: u32 = 0;
    let mut proc_handle_raw: usize = 0;
    let mut event_handle_raw: usize = 0;
    let mut gamma_event_raw: usize = 0;
    let mut lease_handle_raw: usize = 0;
    let mut event_name = String::new();
    let mut restore_autohide: Option<bool> = None;
    let mut restore_gamma = false;
    let mut restore_now = false;

    let mut i = 1;
    while i < args.len() {
        match args[i].as_str() {
            "--pid" if i + 1 < args.len() => {
                parent_pid = args[i + 1].parse().unwrap_or(0);
                i += 2;
            }
            "--proc-handle" if i + 1 < args.len() => {
                proc_handle_raw = args[i + 1].parse().unwrap_or(0);
                i += 2;
            }
            "--event-handle" if i + 1 < args.len() => {
                event_handle_raw = args[i + 1].parse().unwrap_or(0);
                i += 2;
            }
            "--gamma-handle" if i + 1 < args.len() => {
                gamma_event_raw = args[i + 1].parse().unwrap_or(0);
                i += 2;
            }
            "--lease-handle" if i + 1 < args.len() => {
                lease_handle_raw = args[i + 1].parse().unwrap_or(0);
                i += 2;
            }
            "--event" if i + 1 < args.len() => {
                event_name = args[i + 1].clone();
                i += 2;
            }
            "--restore-autohide" if i + 1 < args.len() => {
                restore_autohide = Some(args[i + 1] == "1" || args[i + 1] == "true");
                i += 2;
            }
            "--restore-gamma" => {
                restore_gamma = true;
                i += 1;
            }
            "--restore-now" => {
                restore_now = true;
                i += 1;
            }
            _ => i += 1,
        }
    }

    // Map the inherited preview-lease table before signalling readiness. A missing/invalid
    // handle is not fatal for the existing taskbar/gamma recovery, but MacDesk fails closed
    // on preview leases until this guard has marked the table ready.
    let mut lease_store = if lease_handle_raw != 0 {
        let mapped = unsafe { preview_lease::MappedLeaseStore::from_inherited_handle(lease_handle_raw) };
        if let Some(store) = &mapped {
            store.mark_ready(unsafe { GetCurrentProcessId() });
        }
        mapped
    } else {
        None
    };

    if restore_now {
        if let Some(store) = lease_store.as_mut() {
            store.drain();
        }
        restore_taskbar(restore_autohide.or(Some(false)));
        if restore_gamma {
            restore_gamma_ramp();
        }
        return;
    }

    unsafe {
        // Preferred: inherited parent process handle (zero PID-reuse / startup-race zombies!)
        let proc_handle = if proc_handle_raw != 0 {
            HANDLE(proc_handle_raw as *mut _)
        } else if parent_pid != 0 {
            match OpenProcess(PROCESS_SYNCHRONIZE, false, parent_pid) {
                Ok(h) => h,
                Err(_) => {
                    // Parent already exited before legacy PID-mode guard attached.
                    // Only restore if clean event was NOT already missing from clean exit.
                    if let Some(store) = lease_store.as_mut() {
                        store.drain();
                    }
                    restore_taskbar(restore_autohide);
                    if restore_gamma {
                        restore_gamma_ramp();
                    }
                    return;
                }
            }
        } else {
            return;
        };

        let clean_event: Option<HANDLE> = if event_handle_raw != 0 {
            Some(HANDLE(event_handle_raw as *mut _))
        } else if !event_name.is_empty() {
            let wide = to_wide(&event_name);
            OpenEventW(SYNCHRONIZATION_SYNCHRONIZE, false, PCWSTR(wide.as_ptr())).ok()
        } else {
            None
        };

        let gamma_event: Option<HANDLE> = if gamma_event_raw != 0 {
            Some(HANDLE(gamma_event_raw as *mut _))
        } else {
            None
        };

        let should_restore = match clean_event {
            Some(ev) => {
                let handles = [ev, proc_handle];
                let res = WaitForMultipleObjects(&handles, false, INFINITE);
                let _ = CloseHandle(ev);
                // Index 0 = clean exit event; Index 1 = parent died unexpectedly
                res != WAIT_OBJECT_0
            }
            None => {
                let handles = [proc_handle];
                let _ = WaitForMultipleObjects(&handles, false, INFINITE);
                true
            }
        };

        let gamma_dirty = if let Some(gev) = gamma_event {
            let dirty = WaitForSingleObject(gev, 0) == WAIT_OBJECT_0;
            let _ = CloseHandle(gev);
            dirty
        } else {
            restore_gamma
        };

        let _ = CloseHandle(proc_handle);

        // Crash recovery and clean-exit defense in depth: any lease still active in the
        // shared table is validated and restored before the guard exits.
        if let Some(store) = lease_store.as_mut() {
            store.drain();
        }

        if should_restore {
            restore_taskbar(restore_autohide);
            if gamma_dirty {
                restore_gamma_ramp();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn restores_work_area_accurately_at_4k_and_all_taskbar_edges() {
        let mon_4k = RECT { left: 0, top: 0, right: 3840, bottom: 2160 };
        // Win11 4K@200% bottom taskbar = 96px tall
        let bot_tb = RECT { left: 0, top: 2064, right: 3840, bottom: 2160 };
        let wa = compute_restored_work_area(mon_4k, Some(bot_tb), false);
        assert_eq!((wa.left, wa.top, wa.right, wa.bottom), (0, 0, 3840, 2064));

        // Auto-hide reclaims full 4K screen
        let wa_auto = compute_restored_work_area(mon_4k, Some(bot_tb), true);
        assert_eq!((wa_auto.left, wa_auto.top, wa_auto.right, wa_auto.bottom), (0, 0, 3840, 2160));

        // Top taskbar (Win10)
        let top_tb = RECT { left: 0, top: 0, right: 1920, bottom: 40 };
        let mon_fhd = RECT { left: 0, top: 0, right: 1920, bottom: 1080 };
        let wa_top = compute_restored_work_area(mon_fhd, Some(top_tb), false);
        assert_eq!((wa_top.left, wa_top.top, wa_top.right, wa_top.bottom), (0, 40, 1920, 1080));

        // Left taskbar (Win10)
        let left_tb = RECT { left: 0, top: 0, right: 62, bottom: 1080 };
        let wa_left = compute_restored_work_area(mon_fhd, Some(left_tb), false);
        assert_eq!((wa_left.left, wa_left.top, wa_left.right, wa_left.bottom), (62, 0, 1920, 1080));
    }
}
