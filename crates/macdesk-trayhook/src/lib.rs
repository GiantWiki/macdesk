//! Optional explorer tray hook DLL for MacDesk.
//!
//! Injected into explorer.exe via thread-level `SetWindowsHookExW(WH_CALLWNDPROC, ...)`
//! on the taskbar threads. It only observes `WM_COPYDATA` tray icon packets
//! (dwData == 1, cbData == 1484, magic 0x34753423) that apps send to the shell,
//! extracts the real `uCallbackMessage` / hwnd / uid / uVersion and publishes them
//! into a shared memory table that the MacDesk host reads.
//!
//! The DLL must never panic, allocate on hot paths, or block the shell UI thread.

#![allow(non_snake_case)]

use core::ffi::c_void;
use core::ptr::{null_mut, read_volatile, write_volatile};
use core::sync::atomic::{AtomicPtr, Ordering, fence};

const MAP_NAME_W: [u16; 25] = [
    76, 111, 99, 97, 108, 92, // "Local\"
    77, 97, 99, 68, 101, 115, 107, 84, 114, 97, 121, 72, 111, 111, 107, // "MacDeskTrayHook"
    95, 118, 49, // "_v1"
    0,
];

const PACKET_MAGIC: u32 = 0x3475_3423;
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
const HDR_LOCK: usize = 20;
const HDR_TICK: usize = 24;

const S_HWND: usize = 0;
const S_UID: usize = 4;
const S_CB: usize = 8;
const S_UVER: usize = 12;
const S_PID: usize = 16;
const S_FLAGS: usize = 20;
const S_HICON: usize = 24;

const FILE_MAP_ALL_ACCESS: u32 = 0x000F_001F;
const PAGE_READWRITE: u32 = 0x04;

#[repr(C)]
struct CwpStruct {
    lparam: isize,
    wparam: usize,
    message: u32,
    hwnd: *mut c_void,
}

#[repr(C)]
struct CopyDataStruct {
    dw_data: usize,
    cb_data: u32,
    lp_data: *mut c_void,
}

#[link(name = "kernel32")]
extern "system" {
    fn OpenFileMappingW(desired_access: u32, inherit: i32, name: *const u16) -> *mut c_void;
    fn CreateFileMappingW(
        hfile: *mut c_void,
        attrs: *mut c_void,
        protect: u32,
        max_high: u32,
        max_low: u32,
        name: *const u16,
    ) -> *mut c_void;
    fn MapViewOfFile(
        hmap: *mut c_void,
        access: u32,
        off_high: u32,
        off_low: u32,
        bytes: usize,
    ) -> *mut c_void;
    fn SwitchToThread() -> i32;
    fn GetTickCount() -> u32;
    fn GetCurrentProcessId() -> u32;
}

#[link(name = "user32")]
extern "system" {
    fn CallNextHookEx(hhk: *mut c_void, ncode: i32, wp: usize, lp: isize) -> isize;
    fn GetWindowThreadProcessId(hwnd: *mut c_void, pid: *mut u32) -> u32;
    fn CopyIcon(icon: *mut c_void) -> *mut c_void;
    fn DestroyIcon(icon: *mut c_void) -> i32;
}

/// Replace a slot's HICON with a private copy owned by the hook table.
///
/// Apps (QQ in particular) destroy/recreate their HICON on every unread-flash
/// frame. Copying synchronously while the sender is still blocked inside
/// `SendMessage(WM_COPYDATA)` gives the host a handle with a stable lifetime.
unsafe fn replace_icon(s: *mut u8, new_icon: u32) {
    if new_icon == 0 {
        return;
    }
    let dup = CopyIcon(new_icon as *mut c_void);
    let stored = if dup.is_null() {
        new_icon
    } else {
        dup as usize as u32
    };
    let old = rd(s.add(S_HICON));
    wr(s.add(S_HICON), stored);
    if old != 0 && !dup.is_null() && old != stored {
        DestroyIcon(old as *mut c_void);
    }
}

static VIEW: AtomicPtr<u8> = AtomicPtr::new(null_mut());
static MAP_HANDLE: AtomicPtr<c_void> = AtomicPtr::new(null_mut());

#[inline]
unsafe fn rd(p: *const u8) -> u32 {
    read_volatile(p as *const u32)
}

#[inline]
unsafe fn wr(p: *mut u8, v: u32) {
    write_volatile(p as *mut u32, v);
}

unsafe fn ensure_view() -> *mut u8 {
    let existing = VIEW.load(Ordering::Acquire);
    if !existing.is_null() {
        return existing;
    }
    let mut h = OpenFileMappingW(FILE_MAP_ALL_ACCESS, 0, MAP_NAME_W.as_ptr());
    if h.is_null() {
        h = CreateFileMappingW(
            (-1isize) as *mut c_void,
            null_mut(),
            PAGE_READWRITE,
            0,
            TOTAL_SIZE as u32,
            MAP_NAME_W.as_ptr(),
        );
    }
    if h.is_null() {
        return null_mut();
    }
    let view = MapViewOfFile(h, FILE_MAP_ALL_ACCESS, 0, 0, TOTAL_SIZE) as *mut u8;
    if view.is_null() {
        return null_mut();
    }
    if rd(view.add(HDR_MAGIC)) != HEADER_MAGIC {
        for i in 0..TOTAL_SIZE {
            write_volatile(view.add(i), 0);
        }
        wr(view.add(HDR_MAGIC), HEADER_MAGIC);
        wr(view.add(HDR_VERSION), 1);
        wr(view.add(HDR_SLOT_COUNT), SLOT_COUNT as u32);
        wr(view.add(HDR_SLOT_SIZE), SLOT_SIZE as u32);
    }
    MAP_HANDLE.store(h, Ordering::Release);
    VIEW.store(view, Ordering::Release);
    view
}

unsafe fn lock(view: *mut u8) -> bool {
    let lockp = &*(view.add(HDR_LOCK) as *const core::sync::atomic::AtomicI32);
    for _ in 0..4096 {
        if lockp
            .compare_exchange(0, 1, Ordering::Acquire, Ordering::Relaxed)
            .is_ok()
        {
            return true;
        }
        SwitchToThread();
    }
    false
}

unsafe fn unlock(view: *mut u8) {
    let lockp = &*(view.add(HDR_LOCK) as *const core::sync::atomic::AtomicI32);
    lockp.store(0, Ordering::Release);
}

#[inline]
unsafe fn slot_ptr(view: *mut u8, idx: usize) -> *mut u8 {
    view.add(HEADER_SIZE + idx * SLOT_SIZE)
}

unsafe fn apply_packet(view: *mut u8, p: *const u8) {
    let op = rd(p.add(4));
    let hwnd = rd(p.add(12));
    let uid = rd(p.add(16));
    let cb = rd(p.add(24));
    let uver = rd(p.add(0x328));
    let hicon = rd(p.add(28));

    if hwnd == 0 {
        return;
    }

    let mut pid: u32 = 0;
    GetWindowThreadProcessId(hwnd as *mut c_void, &mut pid);

    if !lock(view) {
        return;
    }

    let seq = rd(view.add(HDR_SEQ));
    wr(view.add(HDR_SEQ), seq.wrapping_add(1) | 1);
    fence(Ordering::SeqCst);

    let mut found: usize = usize::MAX;
    let mut empty: usize = usize::MAX;
    let mut i = 0usize;
    while i < SLOT_COUNT {
        let s = slot_ptr(view, i);
        let flags = rd(s.add(S_FLAGS));
        if flags & 1 != 0 {
            if rd(s.add(S_HWND)) == hwnd && rd(s.add(S_UID)) == uid {
                found = i;
                break;
            }
        } else if empty == usize::MAX {
            empty = i;
        }
        i += 1;
    }

    if op == 2 {
        if found != usize::MAX {
            let s = slot_ptr(view, found);
            let old_icon = rd(s.add(S_HICON));
            wr(s.add(S_FLAGS), 0);
            wr(s.add(S_CB), 0);
            wr(s.add(S_UVER), 0);
            wr(s.add(S_HICON), 0);
            if old_icon != 0 {
                DestroyIcon(old_icon as *mut c_void);
            }
        }
    } else {
        let target = if found != usize::MAX {
            found
        } else if empty != usize::MAX {
            empty
        } else {
            let h = (hwnd ^ uid.wrapping_mul(2_654_435_761)) as usize;
            h % SLOT_COUNT
        };
        let s = slot_ptr(view, target);

        if found != usize::MAX {
            if cb != 0 {
                wr(s.add(S_CB), cb);
            }
            if hicon != 0 {
                replace_icon(s, hicon);
            }
            // uVersion lives at packet +0x328 for every op (NIM_ADD/MODIFY carry it too),
            // so a v4 app that never sends an explicit op=4 packet still gets marked v4.
            if uver != 0 {
                wr(s.add(S_UVER), uver);
            } else if op == 4 {
                wr(s.add(S_UVER), 4);
            }
            if pid != 0 {
                wr(s.add(S_PID), pid);
            }
        } else {
            wr(s.add(S_HWND), hwnd);
            wr(s.add(S_UID), uid);
            wr(s.add(S_CB), cb);
            wr(s.add(S_UVER), if uver != 0 { uver } else if op == 4 { 4 } else { 0 });
            wr(s.add(S_PID), pid);
            let dup = if hicon != 0 {
                CopyIcon(hicon as *mut c_void)
            } else {
                null_mut()
            };
            wr(
                s.add(S_HICON),
                if !dup.is_null() { dup as usize as u32 } else { hicon },
            );
            wr(s.add(S_FLAGS), 1);
        }
    }

    if pid != 0 {
        // keep the sender pid observable for diagnostics (not used for matching)
        let _ = pid;
    }
    wr(view.add(HDR_TICK), GetTickCount());
    let _ = GetCurrentProcessId();

    fence(Ordering::SeqCst);
    wr(view.add(HDR_SEQ), seq.wrapping_add(2) & !1);
    unlock(view);
}

/// WH_CALLWNDPROC hook procedure installed by the host on the taskbar thread.
#[no_mangle]
pub unsafe extern "system" fn MacDeskTrayHookProc(
    code: i32,
    wparam: usize,
    lparam: isize,
) -> isize {
    if code >= 0 && lparam != 0 {
        let cwp = lparam as *const CwpStruct;
        if rd((cwp as *const u8).add(16)) == 0x4a {
            let lp = read_volatile(&(*cwp).lparam);
            if lp != 0 {
                let cd = lp as *const CopyDataStruct;
                if read_volatile(&(*cd).dw_data) == 1
                    && read_volatile(&(*cd).cb_data) == 1484
                    && !(*cd).lp_data.is_null()
                {
                    let p = (*cd).lp_data as *const u8;
                    if rd(p) == PACKET_MAGIC {
                        let view = ensure_view();
                        if !view.is_null() {
                            apply_packet(view, p);
                        }
                    }
                }
            }
        }
    }
    CallNextHookEx(null_mut(), code, wparam, lparam)
}
