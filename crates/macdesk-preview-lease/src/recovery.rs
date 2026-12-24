//! Guard-side recovery of hidden offscreen preview leases.
//!
//! These routines only run after the MacDesk parent is gone (or during its clean-exit
//! drain). Every record is re-validated against the live target window before it is
//! touched: same window, same process instance (PID + creation time) and still carrying
//! our hidden layered/transparent style (plus alpha 0 when it is on-screen). A hidden
//! target that became foreground keeps its position and only loses our style; every other
//! hidden target is returned to the recorded minimized placement, even if the app changed
//! its normal rectangle meanwhile. Records for destroyed/reused windows or windows that
//! no longer carry our hidden signature are dropped without touching the window.

use crate::{LeaseRecord, PreviewLeaseStore, STORE_SLOT_COUNT};
use std::ffi::c_void;
use std::mem::size_of;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    COLORREF, CloseHandle, ERROR_SUCCESS, FILETIME, GetLastError, HWND, SetLastError,
    WIN32_ERROR,
};
use windows::Win32::System::Threading::{
    GetProcessTimes, OpenProcess, PROCESS_QUERY_LIMITED_INFORMATION,
};
use windows::Win32::UI::WindowsAndMessaging::{
    GWL_EXSTYLE, GetForegroundWindow, GetLayeredWindowAttributes, GetWindowLongPtrW,
    GetWindowThreadProcessId, IsIconic, IsWindow,
    LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, SetWindowLongPtrW, SetWindowPlacement,
    WINDOWPLACEMENT, WS_EX_LAYERED, WS_EX_TRANSPARENT,
};

const RETRY_SLEEP: Duration = Duration::from_millis(10);
const ICONIC_VERIFY_TIMEOUT: Duration = Duration::from_millis(120);

/// Returns the process creation time as a stable 64-bit FILETIME key, or `None` when the
/// process cannot be queried or has no creation time (0).
pub fn process_start_time(pid: u32) -> Option<u64> {
    if pid == 0 {
        return None;
    }
    unsafe {
        let handle = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
        let mut creation = FILETIME::default();
        let mut exit = FILETIME::default();
        let mut kernel = FILETIME::default();
        let mut user = FILETIME::default();
        let ok = GetProcessTimes(handle, &mut creation, &mut exit, &mut kernel, &mut user).is_ok();
        let _ = CloseHandle(handle);
        if !ok {
            return None;
        }
        let key = ((creation.dwHighDateTime as u64) << 32) | creation.dwLowDateTime as u64;
        (key != 0).then_some(key)
    }
}

/// Restores `GWL_EXSTYLE` and verifies the read-back. `SetWindowLongPtrW` returns 0 both
/// for "previous style was 0" and failure, so the documented last-error dance is needed.
pub unsafe fn set_exstyle_verified(hwnd: HWND, original_exstyle: isize) -> bool {
    unsafe {
        SetLastError(WIN32_ERROR(ERROR_SUCCESS.0));
        let previous = SetWindowLongPtrW(hwnd, GWL_EXSTYLE, original_exstyle);
        if previous == 0 && GetLastError() != ERROR_SUCCESS {
            return false;
        }
        GetWindowLongPtrW(hwnd, GWL_EXSTYLE) == original_exstyle
    }
}

unsafe fn wait_until_iconic(hwnd: HWND) -> bool {
    let deadline = Instant::now() + ICONIC_VERIFY_TIMEOUT;
    loop {
        if unsafe { IsIconic(hwnd).as_bool() } {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_millis(2));
    }
}

pub(crate) enum Attempt {
    /// Restored and verified; the slot can be cleared.
    Done,
    /// Window or record is no longer ours; clear the slot without touching the window.
    Drop,
    /// Transient failure; keep the slot and try again inside the drain budget.
    Retry,
}

pub(crate) unsafe fn restore_attempt(lease: &LeaseRecord) -> Attempt {
    if lease.hwnd == 0 {
        return Attempt::Drop;
    }
    let hwnd = HWND(lease.hwnd as usize as *mut c_void);
    let foreground = unsafe { IsWindow(Some(hwnd)).as_bool() && GetForegroundWindow() == hwnd };
    unsafe { restore_attempt_with_foreground(lease, foreground) }
}

/// Applies the hidden-preview recovery semantics to a target. `foreground` is injected so
/// both branches are deterministically testable; production passes the live comparison.
///
/// - Identity mismatch / destroyed window / no hidden signature: `Drop` untouched.
/// - Hidden target that is foreground (the user just took it over): clear only our
///   layered/transparent style; never move or minimize it.
/// - Any other hidden target: restore the recorded original minimized placement and
///   style, even if the app or user changed the normal rectangle meanwhile.
unsafe fn restore_attempt_with_foreground(lease: &LeaseRecord, foreground: bool) -> Attempt {
    unsafe {
        if lease.hwnd == 0
            || lease.pid == 0
            || lease.process_start_time == 0
            || lease.placement.length != size_of::<WINDOWPLACEMENT>() as u32
        {
            return Attempt::Drop;
        }
        let hwnd = HWND(lease.hwnd as usize as *mut c_void);
        if !IsWindow(Some(hwnd)).as_bool() {
            return Attempt::Drop;
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        if pid == 0 || pid != lease.pid {
            return Attempt::Drop;
        }
        match process_start_time(pid) {
            Some(start) if start == lease.process_start_time => {}
            _ => return Attempt::Drop,
        }

        let hidden_bits = (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize;
        let exstyle = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
        if exstyle & hidden_bits != hidden_bits {
            // Someone already repaired the style (or the record is stale): not ours anymore.
            return Attempt::Drop;
        }
        // An iconic window with our hidden style bits is a crash between setting the style
        // and finishing begin/restore (alpha may not be 0 yet); its style is still uniquely
        // ours because begin refuses windows that were already layered. A non-iconic window
        // on screen must additionally still be fully transparent.
        if !IsIconic(hwnd).as_bool() {
            let mut key = COLORREF(0);
            let mut alpha = 0u8;
            let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
            if GetLayeredWindowAttributes(hwnd, Some(&mut key), Some(&mut alpha), Some(&mut flags))
                .is_err()
            {
                return Attempt::Retry;
            }
            if flags.0 & LWA_ALPHA.0 == 0 || alpha != 0 {
                return Attempt::Drop;
            }
        }

        if foreground {
            // The user took the window over while it was still hidden. Restore visibility
            // only; moving or minimizing it would fight the user's foreground action.
            return if set_exstyle_verified(hwnd, lease.original_exstyle as isize) {
                Attempt::Done
            } else {
                Attempt::Retry
            };
        }

        // Order: minimize/place first (verify IsIconic), then strip the hidden style and
        // verify the read-back. An already-iconic window may come from a partial begin or
        // a previous partially-failed restore; SetWindowPlacement is idempotent there.
        let original = lease.placement.to_window_placement();
        if SetWindowPlacement(hwnd, &original).is_err() || !wait_until_iconic(hwnd) {
            return Attempt::Retry;
        }
        if !set_exstyle_verified(hwnd, lease.original_exstyle as isize) {
            return Attempt::Retry;
        }
        Attempt::Done
    }
}

/// Drains every active, valid lease in `store` within `budget`. Returns the number of
/// slots resolved (restored or dropped). Slots that still fail transiently stay active.
pub fn drain_preview_leases(store: &mut PreviewLeaseStore, budget: Duration) -> usize {
    if !store.header.layout_compatible() {
        return 0;
    }
    let deadline = Instant::now() + budget;
    let mut resolved = 0usize;
    loop {
        let mut pending = 0usize;
        for index in 0..STORE_SLOT_COUNT {
            let Some(lease) = store.slots[index].snapshot() else {
                continue;
            };
            match unsafe { restore_attempt(&lease.record()) } {
                Attempt::Done | Attempt::Drop => {
                    store.slots[index].clear_active();
                    resolved += 1;
                }
                Attempt::Retry => pending += 1,
            }
        }
        if pending == 0 || Instant::now() >= deadline {
            break;
        }
        std::thread::sleep(RETRY_SLEEP);
    }
    resolved
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::LeasePlacement;
    use std::sync::atomic::{AtomicU32, Ordering};
    use windows::Win32::System::Threading::{AttachThreadInput, GetCurrentThreadId};
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GWL_EXSTYLE, GetForegroundWindow, GetWindowPlacement,
        LWA_ALPHA, SW_SHOW, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE, SetForegroundWindow,
        SetLayeredWindowAttributes, ShowWindow, WINDOW_EX_STYLE, WS_EX_LAYERED,
        WS_EX_TRANSPARENT, WS_POPUP, WS_VISIBLE,
    };
    use windows::core::PCWSTR;

    static FIXTURE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
    static PERSIST_DIR_SEQ: AtomicU32 = AtomicU32::new(0);

    struct Fixture {
        hwnd: HWND,
        keeper: HWND,
    }

    impl Fixture {
        fn new(title: &str) -> Self {
            let class: Vec<u16> = "STATIC\0".encode_utf16().collect();
            let make = |text: &str, x: i32, y: i32, w: i32, h: i32| {
                let text: Vec<u16> = text.encode_utf16().chain(std::iter::once(0)).collect();
                unsafe {
                    CreateWindowExW(
                        WINDOW_EX_STYLE(0),
                        PCWSTR(class.as_ptr()),
                        PCWSTR(text.as_ptr()),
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
                    .expect("create fixture window")
                }
            };
            // A visible, focused keeper owned by this process guarantees the target fixture
            // is never the foreground window while a guard test runs.
            let keeper = make("lease fixture keeper", 40, 40, 240, 140);
            let hwnd = make(title, 120, 120, 360, 220);
            unsafe {
                let _ = ShowWindow(keeper, SW_SHOWNOACTIVATE);
                let _ = SetForegroundWindow(keeper);
                let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                let _ = ShowWindow(hwnd, SW_SHOWMINNOACTIVE);
            }
            let deadline = Instant::now() + Duration::from_secs(2);
            while !unsafe { IsIconic(hwnd).as_bool() } && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(unsafe { IsIconic(hwnd).as_bool() }, "fixture must minimize");
            unsafe {
                if GetForegroundWindow() == hwnd {
                    let _ = SetForegroundWindow(keeper);
                }
                assert_ne!(
                    GetForegroundWindow(),
                    hwnd,
                    "fixture must not be foreground"
                );
            }
            Self { hwnd, keeper }
        }

        fn hwnd(&self) -> HWND {
            self.hwnd
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
                let _ = DestroyWindow(self.keeper);
            }
        }
    }

    struct HiddenState {
        original: WINDOWPLACEMENT,
        original_exstyle: isize,
        pid: u32,
        start: u64,
    }

    fn original_state(fixture: &Fixture) -> HiddenState {
        unsafe {
            let mut original = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            GetWindowPlacement(fixture.hwnd(), &mut original).expect("placement");
            let pid = std::process::id();
            let start = process_start_time(pid).expect("process start time");
            let original_exstyle = GetWindowLongPtrW(fixture.hwnd(), GWL_EXSTYLE);
            assert_eq!(
                original_exstyle & (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize,
                0,
                "fixture must start unlayered"
            );
            HiddenState {
                original,
                original_exstyle,
                pid,
                start,
            }
        }
    }

    fn make_hidden_like_begin(fixture: &Fixture, state: &HiddenState) {
        let hwnd = fixture.hwnd();
        unsafe {
            let hidden_style =
                state.original_exstyle | (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize;
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, hidden_style);
            SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA).expect("alpha 0");
            let mut placement = state.original;
            placement.showCmd = SW_SHOWNOACTIVATE.0 as u32;
            placement.flags.0 = 0;
            SetWindowPlacement(hwnd, &placement).expect("restore in place");
            let deadline = Instant::now() + Duration::from_secs(1);
            while IsIconic(hwnd).as_bool() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                !IsIconic(hwnd).as_bool(),
                "fixture must be restored in place"
            );
        }
    }

    fn publish(
        state: &HiddenState,
        hwnd: HWND,
        store: &mut PreviewLeaseStore,
        placement: LeasePlacement,
    ) -> usize {
        store
            .publish_lease(
                hwnd.0 as usize as u64,
                state.pid,
                state.start,
                placement,
                state.original_exstyle as i64,
            )
            .expect("slot available")
    }

    /// Best-effort foreground acquisition from a background test process.
    unsafe fn force_foreground(hwnd: HWND) -> bool {
        unsafe {
            if GetForegroundWindow() == hwnd {
                return true;
            }
            let foreground = GetForegroundWindow();
            let foreground_thread = if foreground.0.is_null() {
                0
            } else {
                GetWindowThreadProcessId(foreground, None)
            };
            let current_thread = GetCurrentThreadId();
            let attached = foreground_thread != 0
                && foreground_thread != current_thread
                && AttachThreadInput(current_thread, foreground_thread, true).as_bool();
            let _ = ShowWindow(hwnd, SW_SHOW);
            let _ = SetForegroundWindow(hwnd);
            if attached {
                let _ = AttachThreadInput(current_thread, foreground_thread, false);
            }
            GetForegroundWindow() == hwnd
        }
    }

    #[test]
    fn guard_restores_hidden_fixture_window_and_clears_slot() {
        let _serial = FIXTURE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let fixture = Fixture::new("guard restore fixture");
        let state = original_state(&fixture);
        make_hidden_like_begin(&fixture, &state);
        let placement = LeasePlacement::from_window_placement(&state.original);
        let mut store = Box::new(PreviewLeaseStore::default());
        store.init(std::process::id(), state.start);
        let index = publish(&state, fixture.hwnd(), &mut store, placement);
        assert!(store.slots[index].snapshot().is_some());

        let resolved = drain_preview_leases(&mut store, Duration::from_millis(500));
        assert_eq!(resolved, 1);
        assert!(store.slots[index].snapshot().is_none());
        unsafe {
            assert!(
                IsIconic(fixture.hwnd()).as_bool(),
                "window must be minimized again"
            );
            assert_eq!(
                GetWindowLongPtrW(fixture.hwnd(), GWL_EXSTYLE),
                state.original_exstyle,
                "hidden layered/transparent style must be removed"
            );
        }
        // Second drain is a no-op.
        assert_eq!(
            drain_preview_leases(&mut store, Duration::from_millis(50)),
            0
        );
    }

    #[test]
    fn guard_cleans_hidden_style_from_iconic_partial_begin() {
        let _serial = FIXTURE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let fixture = Fixture::new("guard partial begin fixture");
        let state = original_state(&fixture);
        let hidden_bits = (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize;
        unsafe {
            // Crash window: the style was applied while still minimized, but alpha 0 and
            // the on-screen restore had not happened yet.
            SetWindowLongPtrW(
                fixture.hwnd(),
                GWL_EXSTYLE,
                state.original_exstyle | hidden_bits,
            );
        }
        let placement = LeasePlacement::from_window_placement(&state.original);
        let mut store = Box::new(PreviewLeaseStore::default());
        store.init(std::process::id(), state.start);
        let index = publish(&state, fixture.hwnd(), &mut store, placement);
        assert_eq!(
            drain_preview_leases(&mut store, Duration::from_millis(200)),
            1
        );
        assert!(store.slots[index].snapshot().is_none());
        unsafe {
            assert!(IsIconic(fixture.hwnd()).as_bool());
            assert_eq!(
                GetWindowLongPtrW(fixture.hwnd(), GWL_EXSTYLE),
                state.original_exstyle,
                "partially applied hidden style must be stripped from an iconic window"
            );
        }
    }

    #[test]
    fn guard_drops_record_for_wrong_pid_without_touching_window() {
        let _serial = FIXTURE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let fixture = Fixture::new("guard foreign fixture");
        let state = original_state(&fixture);
        make_hidden_like_begin(&fixture, &state);
        let placement = LeasePlacement::from_window_placement(&state.original);
        let mut store = Box::new(PreviewLeaseStore::default());
        store.init(std::process::id(), state.start);
        let hwnd = fixture.hwnd();
        let index = store
            .publish_lease(
                hwnd.0 as usize as u64,
                state.pid.wrapping_add(1),
                state.start,
                placement,
                state.original_exstyle as i64,
            )
            .unwrap();
        assert_eq!(
            drain_preview_leases(&mut store, Duration::from_millis(50)),
            1
        );
        assert!(store.slots[index].snapshot().is_none());
        unsafe {
            assert!(
                !IsIconic(hwnd).as_bool(),
                "foreign record must not minimize"
            );
            let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            assert_ne!(style & WS_EX_LAYERED.0 as isize, 0);
        }
    }

    #[test]
    fn guard_drops_record_for_wrong_process_start_time() {
        let _serial = FIXTURE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let fixture = Fixture::new("guard reused pid fixture");
        let state = original_state(&fixture);
        make_hidden_like_begin(&fixture, &state);
        let placement = LeasePlacement::from_window_placement(&state.original);
        let mut store = Box::new(PreviewLeaseStore::default());
        store.init(std::process::id(), state.start);
        let hwnd = fixture.hwnd();
        let index = store
            .publish_lease(
                hwnd.0 as usize as u64,
                state.pid,
                state.start.wrapping_add(1),
                placement,
                state.original_exstyle as i64,
            )
            .unwrap();
        assert_eq!(
            drain_preview_leases(&mut store, Duration::from_millis(50)),
            1
        );
        assert!(store.slots[index].snapshot().is_none());
        unsafe {
            assert!(
                !IsIconic(hwnd).as_bool(),
                "reused-PID record must not minimize"
            );
        }
    }

    #[test]
    fn guard_restores_hidden_fixture_even_when_normal_rect_changed() {
        let _serial = FIXTURE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let fixture = Fixture::new("guard moved fixture");
        let state = original_state(&fixture);
        make_hidden_like_begin(&fixture, &state);
        let mut placement = LeasePlacement::from_window_placement(&state.original);
        placement.normal_position.left += 17;
        let mut store = Box::new(PreviewLeaseStore::default());
        store.init(std::process::id(), state.start);
        let index = publish(&state, fixture.hwnd(), &mut store, placement);
        assert_eq!(
            drain_preview_leases(&mut store, Duration::from_millis(50)),
            1
        );
        assert!(store.slots[index].snapshot().is_none());
        unsafe {
            assert!(
                IsIconic(fixture.hwnd()).as_bool(),
                "a hidden window whose normal rect drifted must still be restored minimized"
            );
            assert_eq!(
                GetWindowLongPtrW(fixture.hwnd(), GWL_EXSTYLE),
                state.original_exstyle,
                "hidden style must be stripped even after normal rect drift"
            );
            let mut after = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            GetWindowPlacement(fixture.hwnd(), &mut after).expect("placement after restore");
            assert_eq!(after.rcNormalPosition.left, placement.normal_position.left);
            assert_eq!(after.rcNormalPosition.top, placement.normal_position.top);
        }
    }

    #[test]
    fn guard_clears_hidden_style_when_hidden_target_took_foreground() {
        let _serial = FIXTURE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let fixture = Fixture::new("guard foreground fixture");
        let state = original_state(&fixture);
        make_hidden_like_begin(&fixture, &state);
        let placement = LeasePlacement::from_window_placement(&state.original);
        let mut store = Box::new(PreviewLeaseStore::default());
        store.init(std::process::id(), state.start);
        let index = publish(&state, fixture.hwnd(), &mut store, placement);
        unsafe {
            let _ = force_foreground(fixture.hwnd());
            let deadline = Instant::now() + Duration::from_secs(2);
            while GetForegroundWindow() != fixture.hwnd() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
        }
        assert_eq!(
            unsafe { GetForegroundWindow() },
            fixture.hwnd(),
            "fixture must become foreground for this branch"
        );

        assert_eq!(
            drain_preview_leases(&mut store, Duration::from_millis(500)),
            1
        );
        assert!(store.slots[index].snapshot().is_none());
        unsafe {
            assert!(
                !IsIconic(fixture.hwnd()).as_bool(),
                "foreground takeover must not minimize the user's active window"
            );
            assert_eq!(
                GetWindowLongPtrW(fixture.hwnd(), GWL_EXSTYLE),
                state.original_exstyle,
                "foreground takeover must strip our hidden style"
            );
        }
    }

    #[test]
    fn guard_drops_record_when_window_no_longer_has_hidden_style() {
        let _serial = FIXTURE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let fixture = Fixture::new("guard already repaired fixture");
        let state = original_state(&fixture);
        make_hidden_like_begin(&fixture, &state);
        // Simulate the user/app clearing our style before the guard runs: the window is
        // visible again and no longer ours to move.
        unsafe {
            SetWindowLongPtrW(fixture.hwnd(), GWL_EXSTYLE, state.original_exstyle);
        }
        let placement = LeasePlacement::from_window_placement(&state.original);
        let mut store = Box::new(PreviewLeaseStore::default());
        store.init(std::process::id(), state.start);
        let index = publish(&state, fixture.hwnd(), &mut store, placement);
        assert_eq!(
            drain_preview_leases(&mut store, Duration::from_millis(50)),
            1
        );
        assert!(store.slots[index].snapshot().is_none());
        unsafe {
            assert!(
                !IsIconic(fixture.hwnd()).as_bool(),
                "a repaired window must not be minimized by a stale record"
            );
            assert_eq!(
                GetWindowLongPtrW(fixture.hwnd(), GWL_EXSTYLE),
                state.original_exstyle
            );
        }
    }

    #[test]
    fn guard_skips_torn_record_and_leaves_window_untouched() {
        let _serial = FIXTURE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let fixture = Fixture::new("guard torn fixture");
        let state = original_state(&fixture);
        make_hidden_like_begin(&fixture, &state);
        let placement = LeasePlacement::from_window_placement(&state.original);
        let mut store = Box::new(PreviewLeaseStore::default());
        store.init(std::process::id(), state.start);
        let index = publish(&state, fixture.hwnd(), &mut store, placement);
        store.slots[index].checksum ^= 0x55;
        assert_eq!(
            drain_preview_leases(&mut store, Duration::from_millis(50)),
            0
        );
        assert!(
            store.slots[index].snapshot().is_none(),
            "corrupt slot rejected"
        );
        assert!(!unsafe { IsIconic(fixture.hwnd()).as_bool() });
    }

    #[test]
    fn guard_handles_multiple_leases_and_skips_invalid_ones() {
        let _serial = FIXTURE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let first = Fixture::new("guard multi one");
        let second = Fixture::new("guard multi two");
        let first_state = original_state(&first);
        let second_state = original_state(&second);
        make_hidden_like_begin(&first, &first_state);
        make_hidden_like_begin(&second, &second_state);
        let mut store = Box::new(PreviewLeaseStore::default());
        store.init(std::process::id(), first_state.start);
        let a = publish(
            &first_state,
            first.hwnd(),
            &mut store,
            LeasePlacement::from_window_placement(&first_state.original),
        );
        let b = publish(
            &second_state,
            second.hwnd(),
            &mut store,
            LeasePlacement::from_window_placement(&second_state.original),
        );
        // Corrupt the second slot; only the first may be restored.
        store.slots[b].original_exstyle ^= 1;
        assert_eq!(
            drain_preview_leases(&mut store, Duration::from_millis(200)),
            1
        );
        assert!(store.slots[a].snapshot().is_none());
        unsafe {
            assert!(IsIconic(first.hwnd()).as_bool());
            assert!(!IsIconic(second.hwnd()).as_bool());
        }
    }

    #[test]
    fn startup_persisted_record_restores_hidden_fixture_and_removes_file() {
        let _serial = FIXTURE_LOCK.lock().unwrap_or_else(|err| err.into_inner());
        let fixture = Fixture::new("persisted recovery fixture");
        let state = original_state(&fixture);
        make_hidden_like_begin(&fixture, &state);
        let placement = LeasePlacement::from_window_placement(&state.original);
        let dir = std::env::temp_dir().join(format!(
            "macdesk-persisted-recovery-{}-{}",
            std::process::id(),
            PERSIST_DIR_SEQ.fetch_add(1, Ordering::Relaxed)
        ));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("create persisted lease test dir");
        crate::persist::add_lease(
            &dir,
            LeaseRecord {
                hwnd: fixture.hwnd().0 as usize as u64,
                pid: state.pid,
                process_start_time: state.start,
                placement,
                original_exstyle: state.original_exstyle as i64,
            },
        )
        .expect("persist record before mutation");

        let summary = crate::persist::recover_persisted_leases(
            &dir,
            Duration::from_millis(500),
        );
        assert_eq!(summary.restored, 1);
        assert_eq!(summary.dropped, 0);
        assert_eq!(summary.pending, 0);
        assert!(
            !crate::persist::lease_file(&dir).exists(),
            "resolved persisted record must be removed"
        );
        unsafe {
            assert!(
                IsIconic(fixture.hwnd()).as_bool(),
                "startup recovery must restore the recorded minimized state"
            );
            assert_eq!(
                GetWindowLongPtrW(fixture.hwnd(), GWL_EXSTYLE),
                state.original_exstyle
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }
}
