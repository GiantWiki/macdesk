//! Optional explorer tray hook integration.
//!
//! When `macdesk_trayhook.dll` sits next to `macdesk.exe` (or `MACDESK_TRAYHOOK_DLL`
//! points at it), MacDesk installs a thread-level `WH_CALLWNDPROC` hook on the
//! taskbar threads. The DLL observes `WM_COPYDATA` tray-icon packets and publishes
//! each icon's real `uCallbackMessage` / hwnd / uid / uVersion into a shared memory
//! table; this module reads that table and enriches `TrayAppItem`s so the normal
//! `PostMessage` click path works even when the native taskbar is hidden.
//!
//! Everything here is best-effort and optional: if the DLL is missing, the hook
//! fails to install, or no record matches, callers fall back to the existing
//! behaviour (registry discovery + UI Automation).

use macdesk_core::state::TrayAppItem;
use parking_lot::Mutex;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::OnceLock;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;
use windows::core::{PCSTR, PCWSTR, w};
use windows::Win32::Foundation::{
    HANDLE, HINSTANCE, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, WPARAM,
};
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MapViewOfFile, PAGE_READWRITE,
};
use windows::Win32::UI::WindowsAndMessaging::{
    FindWindowW, GetWindowThreadProcessId, HWND_BROADCAST, HHOOK, HOOKPROC,
    RegisterWindowMessageW, SMTO_ABORTIFHUNG, SMTO_BLOCK, SendMessageTimeoutW, SetWindowsHookExW,
    UnhookWindowsHookEx, WH_CALLWNDPROC,
};

const MAP_NAME: &str = "Local\\MacDeskTrayHook_v1";
const HEADER_MAGIC: u32 = 0x4D44_5448; // "MDTH"
const HEADER_SIZE: usize = 64;
const SLOT_SIZE: usize = 32;
const SLOT_COUNT: usize = 256;
const TOTAL_SIZE: usize = HEADER_SIZE + SLOT_SIZE * SLOT_COUNT;

const HDR_SEQ: usize = 0;
const HDR_MAGIC: usize = 4;
const HDR_VERSION: usize = 8;
const HDR_SLOT_COUNT: usize = 12;
const HDR_SLOT_SIZE: usize = 16;
const HDR_TICK: usize = 24;

const S_HWND: usize = 0;
const S_UID: usize = 4;
const S_CB: usize = 8;
const S_UVER: usize = 12;
const S_PID: usize = 16;
const S_FLAGS: usize = 20;
const S_HICON: usize = 24;

/// One tray icon record published by the hook DLL.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HookRecord {
    pub hwnd: u32,
    pub pid: u32,
    pub uid: u32,
    pub callback_msg: u32,
    pub u_version: u32,
    pub h_icon: u32,
}

static MAP_VIEW: OnceLock<usize> = OnceLock::new();
/// Runtime switch driven by `TrayConfig::hook_enabled` (and the env override).
static ENABLED: AtomicBool = AtomicBool::new(false);
/// `MACDESK_TRAYHOOK=0|off` forces the hook off for the whole process, even if config says on.
static FORCED_OFF: AtomicBool = AtomicBool::new(false);
/// Set once the config (or caller) has expressed a preference via `set_enabled`.
static CONFIGURED: AtomicBool = AtomicBool::new(false);
/// True once the DLL was loaded and the worker thread was started.
static DLL_LOADED: AtomicBool = AtomicBool::new(false);

struct TargetHook {
    class: &'static str,
    tid: u32,
    hook: isize,
}

fn targets() -> &'static Mutex<Vec<TargetHook>> {
    static T: OnceLock<Mutex<Vec<TargetHook>>> = OnceLock::new();
    T.get_or_init(|| Mutex::new(Vec::new()))
}

#[inline]
unsafe fn rd32(p: *const u8) -> u32 {
    unsafe { std::ptr::read_volatile(p as *const u32) }
}

#[inline]
unsafe fn wr32(p: *mut u8, v: u32) {
    unsafe { std::ptr::write_volatile(p as *mut u32, v) }
}

fn ensure_started() -> bool {
    static STARTED: OnceLock<bool> = OnceLock::new();
    *STARTED.get_or_init(|| unsafe { do_start() })
}

/// Whether the hook is switched on and has at least one target thread hooked.
pub fn is_active() -> bool {
    ENABLED.load(Ordering::Relaxed) && !targets().lock().is_empty()
}

/// Whether the hook DLL was found and loaded in this process.
pub fn dll_loaded() -> bool {
    DLL_LOADED.load(Ordering::Relaxed)
}

/// Switch the hook on or off at runtime. Enabling starts (or resumes) hooking and
/// broadcasts `TaskbarCreated` so running apps republish their tray icons; disabling
/// unhooks the taskbar threads immediately. The env override `MACDESK_TRAYHOOK=0` wins.
pub fn set_enabled(on: bool) {
    CONFIGURED.store(true, Ordering::Relaxed);
    ENABLED.store(on && !FORCED_OFF.load(Ordering::Relaxed), Ordering::Relaxed);
    let _ = ensure_started();
    ENABLED.store(on && !FORCED_OFF.load(Ordering::Relaxed), Ordering::Relaxed);
}

unsafe fn do_start() -> bool {
    if std::env::var("MACDESK_TRAYHOOK")
        .map(|v| v == "0" || v.eq_ignore_ascii_case("off"))
        .unwrap_or(false)
    {
        FORCED_OFF.store(true, Ordering::Relaxed);
        ENABLED.store(false, Ordering::Relaxed);
        return false;
    }
    // Config may already have switched the hook off before the first hookable call;
    // default to enabled when no `set_enabled` call has happened yet.
    if !CONFIGURED.load(Ordering::Relaxed) {
        ENABLED.store(true, Ordering::Relaxed);
    }
    let dll = match std::env::var("MACDESK_TRAYHOOK_DLL") {
        Ok(p) if !p.is_empty() => PathBuf::from(p),
        _ => match std::env::current_exe() {
            Ok(e) => match e.parent() {
                Some(dir) => dir.join("macdesk_trayhook.dll"),
                None => return false,
            },
            Err(_) => return false,
        },
    };
    if !dll.is_file() {
        return false;
    }

    let name = crate::util::to_wide(MAP_NAME);
    let map: HANDLE = match unsafe {
        CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            None,
            PAGE_READWRITE,
            0,
            TOTAL_SIZE as u32,
            PCWSTR(name.as_ptr()),
        )
    } {
        Ok(h) if !h.0.is_null() => h,
        _ => return false,
    };
    let view = unsafe { MapViewOfFile(map, FILE_MAP_ALL_ACCESS, 0, 0, TOTAL_SIZE) };
    if view.Value.is_null() {
        return false;
    }
    let base = view.Value as *mut u8;
    if unsafe { rd32(base.add(HDR_MAGIC)) } != HEADER_MAGIC {
        for i in 0..TOTAL_SIZE {
            unsafe {
                std::ptr::write_volatile(base.add(i), 0);
            }
        }
        unsafe {
            wr32(base.add(HDR_MAGIC), HEADER_MAGIC);
            wr32(base.add(HDR_VERSION), 1);
            wr32(base.add(HDR_SLOT_COUNT), SLOT_COUNT as u32);
            wr32(base.add(HDR_SLOT_SIZE), SLOT_SIZE as u32);
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::SeqCst);
    }
    let _ = MAP_VIEW.set(base as usize);

    let wide = crate::util::to_wide(&dll.to_string_lossy());
    let module = match unsafe { LoadLibraryW(PCWSTR(wide.as_ptr())) } {
        Ok(m) => m,
        Err(_) => return false,
    };
    let far = unsafe { GetProcAddress(module, PCSTR(b"MacDeskTrayHookProc\0".as_ptr())) };
    let Some(far) = far else {
        return false;
    };
    // SAFETY: the DLL exports `MacDeskTrayHookProc` with the HOOKPROC signature.
    let proc: unsafe extern "system" fn(i32, WPARAM, LPARAM) -> LRESULT =
        unsafe { std::mem::transmute(far) };
    let module_raw = module.0 as isize;
    DLL_LOADED.store(true, Ordering::Relaxed);
    std::thread::Builder::new()
        .name("macdesk-trayhook".into())
        .spawn(move || worker(Some(proc), module_raw))
        .ok();
    true
}

fn worker(proc: HOOKPROC, module_raw: isize) {
    let module = HINSTANCE(module_raw as *mut core::ffi::c_void);
    loop {
        if !ENABLED.load(Ordering::Relaxed) {
            let mut guard = targets().lock();
            for t in guard.drain(..) {
                unsafe {
                    let _ = UnhookWindowsHookEx(HHOOK(t.hook as *mut core::ffi::c_void));
                }
            }
            drop(guard);
            std::thread::sleep(Duration::from_millis(500));
            continue;
        }
        let mut installed_any: u32 = 0;
        for class in ["Shell_TrayWnd", "SystemTray_Main"] {
            let cls_w: Vec<u16> = class.encode_utf16().chain(std::iter::once(0)).collect();
            let hwnd_res = unsafe { FindWindowW(PCWSTR(cls_w.as_ptr()), PCWSTR::null()) };
            let Ok(hwnd) = hwnd_res else { continue };
            if hwnd.0.is_null() {
                continue;
            }
            let tid = unsafe { GetWindowThreadProcessId(hwnd, None) };
            if tid == 0 {
                continue;
            }
            let mut guard = targets().lock();
            if let Some(cur) = guard.iter().find(|t| t.class == class) {
                if cur.tid == tid {
                    continue;
                }
            }
            if let Some(pos) = guard.iter().position(|t| t.class == class) {
                let old = guard.remove(pos);
                unsafe {
                    let _ = UnhookWindowsHookEx(HHOOK(old.hook as *mut core::ffi::c_void));
                }
            }
            match unsafe { SetWindowsHookExW(WH_CALLWNDPROC, proc, Some(module), tid) } {
                Ok(hook) => {
                    guard.push(TargetHook { class, tid, hook: hook.0 as isize });
                    installed_any = tid;
                }
                Err(_) => {}
            }
            drop(guard);
        }
        if installed_any != 0 {
            std::thread::spawn(|| {
                std::thread::sleep(Duration::from_millis(500));
                unsafe {
                    let msg = RegisterWindowMessageW(w!("TaskbarCreated"));
                    if msg != 0 {
                        let _ = SendMessageTimeoutW(
                            HWND_BROADCAST,
                            msg,
                            WPARAM(0),
                            LPARAM(0),
                            SMTO_ABORTIFHUNG | SMTO_BLOCK,
                            2000,
                            None,
                        );
                    }
                }
            });
        }
        std::thread::sleep(Duration::from_millis(2000));
    }
}

fn normalize_path(p: &str) -> String {
    p.trim()
        .trim_matches('"')
        .replace('/', "\\")
        .to_ascii_lowercase()
}

/// Pick the best hook record for a tray item.
///
/// Matches on executable path (preferred) and process id, breaking ties with uid.
/// Records with no callback message are ignored.
pub(crate) fn select_record(
    records: &[HookRecord],
    pid: u32,
    uid: u32,
    hwnd: u32,
    exe_path: &str,
    exe_of: &mut dyn FnMut(u32) -> String,
) -> Option<HookRecord> {
    let exe = normalize_path(exe_path);
    let mut cache: HashMap<u32, String> = HashMap::new();
    let mut best: Option<(u8, HookRecord)> = None;
    for r in records {
        if r.callback_msg == 0 || r.hwnd == 0 {
            continue;
        }
        let pid_hit = pid != 0 && r.pid == pid;
        let exe_hit = if pid_hit || exe.is_empty() || r.pid == 0 {
            false
        } else {
            let e = cache
                .entry(r.pid)
                .or_insert_with(|| normalize_path(&exe_of(r.pid)));
            !e.is_empty() && *e == exe
        };
        if !pid_hit && !exe_hit {
            continue;
        }
        let mut score = 0u8;
        if hwnd != 0 && r.hwnd == hwnd {
            score += 8;
        }
        if exe_hit {
            score += 4;
        }
        if pid_hit {
            score += 2;
        }
        if uid != 0 && r.uid == uid {
            score += 1;
        }
        match &best {
            Some((s, _)) if *s >= score => {}
            _ => best = Some((score, r.clone())),
        }
    }
    best.map(|(_, r)| r)
}

/// Copy a hook record's fields onto a tray item.
pub(crate) fn apply_record(item: &mut TrayAppItem, rec: &HookRecord) {
    if rec.callback_msg == 0 || rec.hwnd == 0 {
        return;
    }
    item.hwnd = rec.hwnd as isize;
    item.uid = rec.uid;
    item.callback_msg = rec.callback_msg;
    if rec.u_version != 0 {
        item.u_version = rec.u_version;
    }
    // The hook record's pid comes from the icon's real hwnd, so it is authoritative
    // even when registry discovery had a stale/zero pid.
    if rec.pid != 0 {
        item.pid = rec.pid;
    }
    if rec.h_icon != 0 {
        item.h_icon = rec.h_icon as isize;
        let key = format!("tray-hook:{:x}:{}:{:x}", rec.hwnd, rec.uid, rec.h_icon);
        if item.icon_key != key {
            item.icon_key = key;
        }
    }
}

unsafe fn validate(hwnd: u32, pid: u32) -> bool {
    let h = HWND(hwnd as *mut core::ffi::c_void);
    if !unsafe { windows::Win32::UI::WindowsAndMessaging::IsWindow(Some(h)).as_bool() } {
        return false;
    }
    if pid != 0 && !crate::windows::window_belongs_to_process(hwnd as isize, pid) {
        return false;
    }
    true
}

unsafe fn snapshot_from(view: *const u8) -> Vec<HookRecord> {
    for _ in 0..128 {
        let s1 = unsafe { rd32(view.add(HDR_SEQ)) };
        if s1 & 1 != 0 {
            std::hint::spin_loop();
            continue;
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        let slots = unsafe { rd32(view.add(HDR_SLOT_COUNT)) } as usize;
        let slots = if slots == 0 || slots > SLOT_COUNT {
            SLOT_COUNT
        } else {
            slots
        };
        let mut out = Vec::new();
        for i in 0..slots {
            let base = unsafe { view.add(HEADER_SIZE + i * SLOT_SIZE) };
            let flags = unsafe { rd32(base.add(S_FLAGS)) };
            if flags & 1 == 0 {
                continue;
            }
            let hwnd = unsafe { rd32(base.add(S_HWND)) };
            let uid = unsafe { rd32(base.add(S_UID)) };
            let cb = unsafe { rd32(base.add(S_CB)) };
            let uver = unsafe { rd32(base.add(S_UVER)) };
            let pid = unsafe { rd32(base.add(S_PID)) };
            let hicon = unsafe { rd32(base.add(S_HICON)) };
            if hwnd == 0 || !unsafe { validate(hwnd, pid) } {
                continue;
            }
            out.push(HookRecord {
                hwnd,
                pid,
                uid,
                callback_msg: cb,
                u_version: uver,
                h_icon: hicon,
            });
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        let s2 = unsafe { rd32(view.add(HDR_SEQ)) };
        if s1 == s2 {
            return out;
        }
    }
    Vec::new()
}

/// Read all live tray icon records published by the hook DLL.
pub fn snapshot() -> Vec<HookRecord> {
    if !ensure_started() || !ENABLED.load(Ordering::Relaxed) {
        return Vec::new();
    }
    let Some(&ptr) = MAP_VIEW.get() else {
        return Vec::new();
    };
    unsafe { snapshot_from(ptr as *const u8) }
}

/// Cheap change-detection hash over the live hook table (header tick + every
/// occupied slot field). Returns 0 when the hook is disabled or the shared
/// mapping is not open, so UI-thread callers can poll it without starting the
/// hook. Callers should treat 0 as "unknown" and not as a change.
pub fn signature() -> u64 {
    if !ENABLED.load(Ordering::Relaxed) {
        return 0;
    }
    let Some(&ptr) = MAP_VIEW.get() else {
        return 0;
    };
    let view = ptr as *const u8;
    for _ in 0..128 {
        let s1 = unsafe { rd32(view.add(HDR_SEQ)) };
        if s1 & 1 != 0 {
            std::hint::spin_loop();
            continue;
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        let mut h: u64 = 0xcbf2_9ce4_8422_2325;
        let mut mix = |v: u32| {
            h ^= v as u64;
            h = h.wrapping_mul(0x0000_0100_0000_01b3);
        };
        mix(unsafe { rd32(view.add(HDR_TICK)) });
        let slots = unsafe { rd32(view.add(HDR_SLOT_COUNT)) } as usize;
        let slots = if slots == 0 || slots > SLOT_COUNT {
            SLOT_COUNT
        } else {
            slots
        };
        for i in 0..slots {
            let base = unsafe { view.add(HEADER_SIZE + i * SLOT_SIZE) };
            let flags = unsafe { rd32(base.add(S_FLAGS)) };
            if flags & 1 == 0 {
                continue;
            }
            mix(i as u32);
            mix(flags);
            for off in [S_HWND, S_UID, S_CB, S_UVER, S_PID, S_HICON] {
                mix(unsafe { rd32(base.add(off)) });
            }
        }
        std::sync::atomic::fence(std::sync::atomic::Ordering::Acquire);
        let s2 = unsafe { rd32(view.add(HDR_SEQ)) };
        if s1 == s2 {
            return h;
        }
    }
    0
}

/// Enrich registry-discovered tray items that have no callback message.
pub fn apply_to_items(items: &mut [TrayAppItem]) {
    if !ensure_started() || !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let Some(&ptr) = MAP_VIEW.get() else {
        return;
    };
    let records = unsafe { snapshot_from(ptr as *const u8) };
    if records.is_empty() {
        return;
    }
    let mut exe_cache: HashMap<u32, String> = HashMap::new();
    for r in &records {
        exe_cache
            .entry(r.pid)
            .or_insert_with(|| crate::traybridge::query_pid_exe(r.pid));
    }
    for it in items.iter_mut() {
        if it.is_system {
            continue;
        }
        // Refresh every non-system item against the live hook table: legacy-toolbar
        // items can carry a stale callback_msg/hwnd after an app restart or taskbar
        // rebuild, and the hook table is authoritative.
        let mut exe_of = |pid: u32| exe_cache.get(&pid).cloned().unwrap_or_default();
        if let Some(rec) = select_record(
            &records,
            it.pid,
            it.uid,
            it.hwnd as u32,
            &it.exe_path,
            &mut exe_of,
        ) {
            apply_record(it, &rec);
        }
    }
}

/// Re-resolve a tray item against the hook table right before clicking.
pub fn enrich_item(item: &mut TrayAppItem) {
    if item.is_system {
        return;
    }
    if !ensure_started() || !ENABLED.load(Ordering::Relaxed) {
        return;
    }
    let Some(&ptr) = MAP_VIEW.get() else {
        return;
    };
    let records = unsafe { snapshot_from(ptr as *const u8) };
    if records.is_empty() {
        return;
    }
    let mut exe_cache: HashMap<u32, String> = HashMap::new();
    for r in &records {
        exe_cache
            .entry(r.pid)
            .or_insert_with(|| crate::traybridge::query_pid_exe(r.pid));
    }
    let mut exe_of = |pid: u32| exe_cache.get(&pid).cloned().unwrap_or_default();
    if let Some(rec) = select_record(
        &records,
        item.pid,
        item.uid,
        item.hwnd as u32,
        &item.exe_path,
        &mut exe_of,
    ) {
        apply_record(item, &rec);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rec(pid: u32, uid: u32, cb: u32) -> HookRecord {
        HookRecord {
            hwnd: 0x1000 + pid,
            pid,
            uid,
            callback_msg: cb,
            u_version: 0,
            h_icon: 0,
        }
    }

    fn item(pid: u32, uid: u32, exe: &str) -> TrayAppItem {
        TrayAppItem {
            pid,
            uid,
            exe_path: exe.to_string(),
            ..Default::default()
        }
    }

    #[test]
    fn prefers_pid_and_uid_match() {
        let records = vec![rec(10, 1, 0x401), rec(20, 2, 0x402), rec(30, 3, 0x403)];
        let mut exe_of = |_pid: u32| String::new();
        let got = select_record(&records, 20, 2, 0, "", &mut exe_of).unwrap();
        assert_eq!(got.callback_msg, 0x402);
    }

    #[test]
    fn matches_by_exe_when_pid_differs() {
        let records = vec![rec(10, 1, 0x401), rec(20, 2, 0x402)];
        let mut exe_of = |pid: u32| {
            if pid == 10 {
                r"C:\Program Files\QQ\QQ.exe".to_string()
            } else {
                r"C:\Program Files\WeChat\WeChat.exe".to_string()
            }
        };
        let got = select_record(
            &records,
            0,
            0,
            0,
            r"c:\program files\wechat\wechat.exe",
            &mut exe_of,
        )
        .unwrap();
        assert_eq!(got.callback_msg, 0x402);
    }

    #[test]
    fn ignores_records_without_callback() {
        let records = vec![rec(10, 1, 0), rec(10, 2, 0x401)];
        let mut exe_of = |_pid: u32| String::new();
        let got = select_record(&records, 10, 1, 0, "", &mut exe_of).unwrap();
        assert_eq!(got.uid, 2);
        assert_eq!(select_record(&[rec(10, 1, 0)], 10, 1, 0, "", &mut exe_of), None);
    }

    #[test]
    fn apply_fills_callback_fields() {
        let mut it = item(0, 0, r"C:\app\app.exe");
        let r = HookRecord {
            hwnd: 0x1234,
            pid: 77,
            uid: 3,
            callback_msg: 0x8001,
            u_version: 4,
            h_icon: 0x1234,
        };
        apply_record(&mut it, &r);
        assert_eq!(it.hwnd, 0x1234);
        assert_eq!(it.pid, 77);
        assert_eq!(it.uid, 3);
        assert_eq!(it.callback_msg, 0x8001);
        assert_eq!(it.u_version, 4);

        let mut stale = item(55, 0, r"C:\app\app.exe");
        apply_record(&mut stale, &r);
        assert_eq!(stale.pid, 77);
    }
}
