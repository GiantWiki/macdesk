use crate::util::{hwnd_from_isize, hwnd_to_isize, to_wide};
use parking_lot::Mutex;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::OnceLock;
use windows::core::{BOOL, PCWSTR};
use windows::Win32::Foundation::{
    CloseHandle, DuplicateHandle, DUPLICATE_HANDLE_OPTIONS, HANDLE, HWND, LPARAM, RECT, WPARAM,
};
use windows::Win32::Graphics::Gdi::{CreateRectRgn, DeleteObject, SetWindowRgn, HRGN};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentProcess, GetCurrentThreadId, ResetEvent, SetEvent,
    PROCESS_SYNCHRONIZE,
};
use windows::Win32::UI::Accessibility::{SetWinEventHook, UnhookWinEvent, HWINEVENTHOOK};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, EnumChildWindows, FindWindowExW, FindWindowW, GetAncestor, GetClassNameW,
    GetMessageW, GetWindowRect, GetWindowThreadProcessId, IsWindow, IsWindowVisible,
    PostThreadMessageW, SetWindowPos, ShowWindowAsync, TranslateMessage, EVENT_OBJECT_CREATE,
    EVENT_OBJECT_SHOW, GA_ROOT, MSG, SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOSIZE,
    SWP_NOZORDER, SW_HIDE, WINEVENT_OUTOFCONTEXT, WM_QUIT,
};

struct OsdState {
    clipped_hwnds: HashSet<isize>,
    orig_pos: HashMap<isize, (i32, i32)>,
}

static OSD_STATE: OnceLock<Mutex<OsdState>> = OnceLock::new();
static HIDE_OSD: AtomicBool = AtomicBool::new(false);
static HIDE_TASKBAR: AtomicBool = AtomicBool::new(false);
// Serialize policy changes with in-flight secondary taskbar events so a queued SHOW
// cannot re-clip the taskbar after MacDesk has restored it.
static HIDE_SECONDARY_TASKBARS: std::sync::Mutex<bool> = std::sync::Mutex::new(false);
static CHECK_SECONDARY_TASKBARS: AtomicBool = AtomicBool::new(false);
static HOOK_STARTED: AtomicBool = AtomicBool::new(false);
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);
static EXPLORER_PID: AtomicU32 = AtomicU32::new(0);

fn osd_state() -> &'static Mutex<OsdState> {
    OSD_STATE.get_or_init(|| {
        Mutex::new(OsdState {
            clipped_hwnds: HashSet::new(),
            orig_pos: HashMap::new(),
        })
    })
}

fn find_explorer_pid() -> u32 {
    unsafe {
        let cls = to_wide("Shell_TrayWnd");
        if let Ok(tray) = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null()) {
            if !tray.0.is_null() {
                let mut pid = 0u32;
                GetWindowThreadProcessId(tray, Some(&mut pid));
                return pid;
            }
        }
    }
    0
}

fn get_class_name(hwnd: HWND) -> String {
    unsafe {
        let mut buf = [0u16; 64];
        let n = GetClassNameW(hwnd, &mut buf);
        if n > 0 {
            String::from_utf16_lossy(&buf[..n as usize])
        } else {
            String::new()
        }
    }
}

fn has_directui_child(root: HWND) -> bool {
    unsafe {
        let ui_cls = to_wide("DirectUIHWND");
        if let Ok(direct) = FindWindowExW(Some(root), None, PCWSTR(ui_cls.as_ptr()), PCWSTR::null())
        {
            if !direct.0.is_null() {
                return true;
            }
        }
        // Check nested children too (handles Win10 19045 rebuilt OSD hosts)
        struct Ctx {
            found: bool,
        }
        unsafe extern "system" fn cb(child: HWND, lparam: LPARAM) -> BOOL {
            unsafe {
                let ctx = &mut *(lparam.0 as *mut Ctx);
                if get_class_name(child) == "DirectUIHWND" {
                    ctx.found = true;
                    return BOOL(0);
                }
                BOOL(1)
            }
        }
        let mut ctx = Ctx { found: false };
        let _ = EnumChildWindows(Some(root), Some(cb), LPARAM(&mut ctx as *mut Ctx as isize));
        ctx.found
    }
}

fn is_native_osd_host(hwnd: HWND, exp_pid: u32) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    unsafe {
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if exp_pid != 0 && pid != exp_pid {
            return false;
        }
    }
    has_directui_child(hwnd)
}

fn suppress_osd_hwnd(hwnd: HWND) {
    let hid = hwnd_to_isize(hwnd);
    unsafe {
        let mut rc = RECT::default();
        let mut on_screen = false;
        if GetWindowRect(hwnd, &mut rc).is_ok() && rc.left > -16000 && rc.top > -16000 {
            on_screen = true;
            let mut st = osd_state().lock();
            st.orig_pos.entry(hid).or_insert((rc.left, rc.top));
        }

        let first_clip = {
            let mut st = osd_state().lock();
            if st.clipped_hwnds.len() > 24 {
                st.clipped_hwnds
                    .retain(|&h| IsWindow(Some(hwnd_from_isize(h))).as_bool());
                st.orig_pos
                    .retain(|&h, _| IsWindow(Some(hwnd_from_isize(h))).as_bool());
            }
            st.clipped_hwnds.insert(hid)
        };

        // Clip 100% of pixels to an empty 0x0 region AND park off-screen asynchronously
        // (SWP_ASYNCWINDOWPOS avoids cross-process blocking on Explorer's UI thread during startup!)
        if first_clip || on_screen {
            let empty_rgn = CreateRectRgn(0, 0, 0, 0);
            if !empty_rgn.is_invalid() {
                if SetWindowRgn(hwnd, Some(empty_rgn), false) == 0 {
                    let _ = DeleteObject(empty_rgn.into());
                }
            }
            let _ = SetWindowPos(
                hwnd,
                None,
                -32000,
                -32000,
                0,
                0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
            );
        }

        if IsWindowVisible(hwnd).as_bool() {
            // Single async SW_HIDE only (NEVER SW_MINIMIZE, which causes Explorer 50% CPU spin!)
            let _ = ShowWindowAsync(hwnd, SW_HIDE);
        }
    }
}

fn scan_and_clip_all_native_osd() {
    let exp_pid = find_explorer_pid();
    if exp_pid != 0 {
        EXPLORER_PID.store(exp_pid, Ordering::Relaxed);
    }
    unsafe {
        let host_cls = to_wide("NativeHWNDHost");
        let mut after = HWND::default();
        for _ in 0..64 {
            match FindWindowExW(None, Some(after), PCWSTR(host_cls.as_ptr()), PCWSTR::null()) {
                Ok(h) if !h.0.is_null() => {
                    // Proactively clip even currently-hidden NativeHWNDHost windows so Frame 1 never appears!
                    if is_native_osd_host(h, exp_pid) {
                        suppress_osd_hwnd(h);
                    }
                    after = h;
                }
                _ => break,
            }
        }
    }
}

fn restore_all_native_osd() {
    let (clipped, saved) = {
        let mut st = osd_state().lock();
        let c: Vec<isize> = st.clipped_hwnds.drain().collect();
        let s: HashMap<isize, (i32, i32)> = st.orig_pos.drain().collect();
        (c, s)
    };
    unsafe {
        for hid in clipped {
            let h = hwnd_from_isize(hid);
            if !IsWindow(Some(h)).as_bool() {
                continue;
            }
            let _ = SetWindowRgn(h, Some(HRGN::default()), true);
            if let Some(&(ox, oy)) = saved.get(&hid) {
                let _ = SetWindowPos(
                    h,
                    None,
                    ox,
                    oy,
                    0,
                    0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE | SWP_ASYNCWINDOWPOS,
                );
            }
        }
    }
}

fn should_hide_taskbar_class(cls: &str, primary: bool, secondary: bool) -> bool {
    match cls {
        "Shell_TrayWnd" => primary,
        "Shell_SecondaryTrayWnd" => secondary,
        _ => false,
    }
}

unsafe extern "system" fn osd_winevent_proc(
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
    if event != EVENT_OBJECT_SHOW && event != EVENT_OBJECT_CREATE {
        return;
    }
    let hide_osd = HIDE_OSD.load(Ordering::Relaxed);
    let hide_tb = HIDE_TASKBAR.load(Ordering::Relaxed);
    let hide_secondary = CHECK_SECONDARY_TASKBARS.load(Ordering::Relaxed);
    if !hide_osd && !hide_tb && !hide_secondary {
        return;
    }
    let exp_pid = EXPLORER_PID.load(Ordering::Relaxed);
    let cls = get_class_name(hwnd);
    if hide_secondary && cls == "Shell_SecondaryTrayWnd" {
        let hidden = HIDE_SECONDARY_TASKBARS.lock().unwrap_or_else(|err| err.into_inner());
        if should_hide_taskbar_class(&cls, false, *hidden)
            && (event == EVENT_OBJECT_SHOW
                || unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindowVisible(hwnd) }.as_bool())
        {
            unsafe { crate::windows::set_taskbar_hwnd_visible(hwnd, false) };
        }
        return;
    }
    if should_hide_taskbar_class(&cls, hide_tb, false) {
        unsafe {
            let empty_rgn = CreateRectRgn(0, 0, 0, 0);
            if !empty_rgn.is_invalid() {
                if SetWindowRgn(hwnd, Some(empty_rgn), false) == 0 {
                    let _ = DeleteObject(empty_rgn.into());
                }
            }
            let _ = ShowWindowAsync(hwnd, SW_HIDE);
        }
        return;
    }
    if !hide_osd {
        return;
    }
    if cls == "NativeHWNDHost" {
        if is_native_osd_host(hwnd, exp_pid) {
            suppress_osd_hwnd(hwnd);
        }
    } else if cls == "DirectUIHWND" {
        let root = unsafe { GetAncestor(hwnd, GA_ROOT) };
        if !root.0.is_null() && root != hwnd && get_class_name(root) == "NativeHWNDHost" {
            if is_native_osd_host(root, exp_pid) {
                suppress_osd_hwnd(root);
            }
        }
    }
}

fn ensure_osd_hook_thread() {
    if HOOK_STARTED.swap(true, Ordering::SeqCst) {
        return;
    }
    let exp_pid = find_explorer_pid();
    EXPLORER_PID.store(exp_pid, Ordering::Relaxed);
    std::thread::Builder::new()
        .name("macdesk-osd-hook".into())
        .spawn(move || unsafe {
            let tid = GetCurrentThreadId();
            HOOK_THREAD_ID.store(tid, Ordering::Release);
            let hook = SetWinEventHook(
                EVENT_OBJECT_CREATE,
                EVENT_OBJECT_SHOW,
                None,
                Some(osd_winevent_proc),
                exp_pid,
                0,
                WINEVENT_OUTOFCONTEXT,
            );
            if hook.is_invalid() {
                HOOK_THREAD_ID.store(0, Ordering::Release);
                HOOK_STARTED.store(false, Ordering::SeqCst);
                return;
            }
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = UnhookWinEvent(hook);
            let _ = HOOK_THREAD_ID.compare_exchange(tid, 0, Ordering::AcqRel, Ordering::Relaxed);
            HOOK_STARTED.store(false, Ordering::SeqCst);
        })
        .ok();
}

/// Cleanly posts `WM_QUIT` to the Explorer OSD/Taskbar WinEvent hook thread on shutdown.
pub fn stop_osd_hook_thread() {
    let tid = HOOK_THREAD_ID.swap(0, Ordering::AcqRel);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
    HOOK_STARTED.store(false, Ordering::SeqCst);
}

/// Re-binds the Explorer `SetWinEventHook` after `explorer.exe` crashes and restarts (`TaskbarCreated`).
pub fn restart_osd_hook_for_explorer() {
    stop_osd_hook_thread();
    if HIDE_OSD.load(Ordering::Relaxed) || HIDE_TASKBAR.load(Ordering::Relaxed)
        || CHECK_SECONDARY_TASKBARS.load(Ordering::Relaxed)
    {
        ensure_osd_hook_thread();
        if HIDE_OSD.load(Ordering::Relaxed) {
            std::thread::spawn(scan_and_clip_all_native_osd);
        }
    }
}

/// Suppresses (0x0 region clip + offscreen park + Explorer SetWinEventHook) or cleanly restores
/// the Windows 10 native black Volume/Media OSD box (`NativeHWNDHost` -> `DirectUIHWND`).
pub fn suppress_win10_native_osd(hide: bool) {
    HIDE_OSD.store(hide, Ordering::Relaxed);
    if hide {
        ensure_osd_hook_thread();
        // Run initial Explorer OSD scan off the UI thread so startup NEVER blocks on explorer.exe!
        std::thread::spawn(scan_and_clip_all_native_osd);
    } else {
        restore_all_native_osd();
    }
}

/// Event-driven Win10/11 Taskbar hide guard inside the same zero-CPU Explorer `SetWinEventHook`
/// (replaces 1.2s polling of `ensure_taskbar_hidden()`!).
pub fn set_taskbar_guard_hidden(hide: bool) {
    HIDE_TASKBAR.store(hide, Ordering::Relaxed);
    if hide {
        ensure_osd_hook_thread();
    }
}

pub(crate) fn set_secondary_taskbar_guard_hidden(hide: bool) -> bool {
    let mut hidden = HIDE_SECONDARY_TASKBARS.lock().unwrap_or_else(|err| err.into_inner());
    let previous = std::mem::replace(&mut *hidden, hide);
    CHECK_SECONDARY_TASKBARS.store(hide, Ordering::Relaxed);
    drop(hidden);
    if hide {
        ensure_osd_hook_thread();
    }
    previous
}

/// Spawns `macdesk-guard.exe` with inherited parent-process & clean-exit/gamma handles
/// (zero PID-reuse zombies, zero named-event startup races, and clean child reaping on exit!).
pub struct CrashGuardHandle {
    clean_event: Option<HANDLE>,
    gamma_event: Option<HANDLE>,
    dup_parent: Option<HANDLE>,
    child: Option<std::process::Child>,
}

impl CrashGuardHandle {
    pub fn spawn(restore_autohide: bool) -> Self {
        let sa = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: std::ptr::null_mut(),
            bInheritHandle: BOOL(1),
        };
        let clean_event = unsafe { CreateEventW(Some(&sa), true, false, PCWSTR::null()).ok() };
        let gamma_event = unsafe { CreateEventW(Some(&sa), true, false, PCWSTR::null()).ok() };
        let mut dup_proc = HANDLE::default();
        let dup_parent = unsafe {
            let cur = GetCurrentProcess();
            if DuplicateHandle(
                cur,
                cur,
                cur,
                &mut dup_proc,
                PROCESS_SYNCHRONIZE.0,
                true,
                DUPLICATE_HANDLE_OPTIONS(0),
            )
            .is_ok()
                && !dup_proc.is_invalid()
            {
                Some(dup_proc)
            } else {
                None
            }
        };
        let mut lease = crate::preview_lease::create_inheritable_store();

        let mut child = None;
        if let (Some(dp), Some(ev)) = (dup_parent, clean_event) {
            if let Ok(exe) = std::env::current_exe() {
                if let Some(dir) = exe.parent() {
                    let guard_exe = dir.join("macdesk-guard.exe");
                    if guard_exe.exists() {
                        let mut cmd = std::process::Command::new(guard_exe);
                        cmd.args([
                            "--proc-handle",
                            &(dp.0 as usize).to_string(),
                            "--event-handle",
                            &(ev.0 as usize).to_string(),
                            "--restore-autohide",
                            if restore_autohide { "1" } else { "0" },
                        ]);
                        if let Some(gev) = gamma_event {
                            cmd.args(["--gamma-handle", &(gev.0 as usize).to_string()]);
                        }
                        if let Some(mapping) = lease.as_ref() {
                            cmd.args(["--lease-handle", &mapping.raw_handle().to_string()]);
                        }
                        child = cmd.spawn().ok();
                    }
                }
            }
        }
        // Handshake: the guard maps the shared lease table and marks it ready. Until then
        // (or if the guard fails/exits) preview leases fail closed in `begin_offscreen_preview`.
        match (child.as_mut(), lease.take()) {
            (Some(ch), Some(mapping)) => {
                let ready = mapping.wait_until_ready(
                    std::time::Duration::from_millis(2500),
                    || matches!(ch.try_wait(), Ok(None)),
                );
                if !ready {
                    mapping.release();
                } else {
                    let _ = crate::preview_lease::activate_process_store(mapping, ch.id());
                }
            }
            (_, Some(mapping)) => mapping.release(),
            _ => {}
        }

        Self {
            clean_event,
            gamma_event,
            dup_parent,
            child,
        }
    }

    /// Tells the guard whether display gamma has actually been modified by Night Shift / dimming,
    /// so a crash never clobbers the user's ICC calibration when Night Shift wasn't active!
    pub fn set_gamma_dirty(&self, dirty: bool) {
        if let Some(gev) = self.gamma_event {
            unsafe {
                if dirty {
                    let _ = SetEvent(gev);
                } else {
                    let _ = ResetEvent(gev);
                }
            }
        }
    }

    pub fn signal_clean_exit(&mut self) {
        if let Some(ev) = self.clean_event.take() {
            unsafe {
                let _ = SetEvent(ev);
                // Reap guard quickly so macdesk-guard.exe is NEVER left lingering/locking the binary!
                if let Some(mut ch) = self.child.take() {
                    // Let the guard drain any residual preview leases (its own drain budget
                    // is 900 ms) before force-reaping it.
                    let deadline = std::time::Instant::now() + std::time::Duration::from_millis(1500);
                    let mut exited = false;
                    while std::time::Instant::now() < deadline {
                        if let Ok(Some(_)) = ch.try_wait() {
                            exited = true;
                            break;
                        }
                        std::thread::sleep(std::time::Duration::from_millis(12));
                    }
                    if !exited {
                        let _ = ch.kill();
                        let _ = ch.wait();
                    }
                }
                let _ = CloseHandle(ev);
            }
        } else if let Some(mut ch) = self.child.take() {
            let _ = ch.kill();
            let _ = ch.wait();
        }
        if let Some(gev) = self.gamma_event.take() {
            unsafe {
                let _ = CloseHandle(gev);
            }
        }
        if let Some(dp) = self.dup_parent.take() {
            unsafe {
                let _ = CloseHandle(dp);
            }
        }
    }
}

impl Drop for CrashGuardHandle {
    fn drop(&mut self) {
        self.signal_clean_exit();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn taskbar_guard_keeps_monitor_policies_independent() {
        assert!(should_hide_taskbar_class("Shell_TrayWnd", true, false));
        assert!(!should_hide_taskbar_class("Shell_SecondaryTrayWnd", true, false));
        assert!(!should_hide_taskbar_class("Shell_TrayWnd", false, true));
        assert!(should_hide_taskbar_class("Shell_SecondaryTrayWnd", false, true));
        assert!(!should_hide_taskbar_class("Progman", true, true));
    }
}
