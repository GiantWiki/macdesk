//! Guard-side mapping of the inherited preview-lease table (protocol: `macdesk-preview-lease`).

use macdesk_preview_lease::PreviewLeaseStore;
use std::mem::size_of;
use std::time::Duration;
use windows::Win32::Foundation::{CloseHandle, HANDLE};
use windows::Win32::System::Memory::{
    FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, UnmapViewOfFile,
};

/// Worst-case budget for draining active leases before the guard exits. Normal restores
/// finish in one pass; the budget only bounds retries for transient failures so a clean
/// exit never hangs the parent's shutdown for long.
const DRAIN_BUDGET: Duration = Duration::from_millis(900);

/// The guard's view of the pagefile-backed lease table that MacDesk created before spawning us.
pub(crate) struct MappedLeaseStore {
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    store: *mut PreviewLeaseStore,
}

impl MappedLeaseStore {
    /// Maps the inherited `--lease-handle` section (closing our duplicate of the handle),
    /// validates its header magic/version/size/slot count, and returns `None` if unusable.
    pub(crate) unsafe fn from_inherited_handle(raw: usize) -> Option<Self> {
        if raw == 0 || raw == usize::MAX {
            return None;
        }
        unsafe {
            let handle = HANDLE(raw as *mut std::ffi::c_void);
            let view = MapViewOfFile(
                handle,
                FILE_MAP_ALL_ACCESS,
                0,
                0,
                size_of::<PreviewLeaseStore>(),
            );
            let _ = CloseHandle(handle);
            if view.Value.is_null() {
                return None;
            }
            let store = view.Value as *mut PreviewLeaseStore;
            if !(*store).header.layout_compatible() {
                let _ = UnmapViewOfFile(view);
                return None;
            }
            Some(Self { view, store })
        }
    }

    /// Tells MacDesk that the guard has the table mapped and is ready to restore leases.
    pub(crate) fn mark_ready(&self, guard_pid: u32) {
        unsafe {
            (*self.store).header.mark_guard_ready(guard_pid);
        }
    }

    /// Restores and clears every validated active lease (used both on parent crash and
    /// as defense in depth on clean exit).
    pub(crate) fn drain(&mut self) -> usize {
        unsafe {
            macdesk_preview_lease::recovery::drain_preview_leases(&mut *self.store, DRAIN_BUDGET)
        }
    }
}

impl Drop for MappedLeaseStore {
    fn drop(&mut self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use macdesk_preview_lease::{LeasePlacement, PreviewLeaseSlot};
    use std::time::Instant;
    use windows::Win32::Foundation::{COLORREF, HWND, INVALID_HANDLE_VALUE};
    use windows::Win32::System::Memory::{CreateFileMappingW, MapViewOfFile, PAGE_READWRITE};
    use windows::Win32::System::Threading::GetCurrentProcessId;
    use windows::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DestroyWindow, GWL_EXSTYLE, GetForegroundWindow,
        GetLayeredWindowAttributes, GetWindowLongPtrW, GetWindowPlacement, IsIconic,
        LAYERED_WINDOW_ATTRIBUTES_FLAGS, LWA_ALPHA, SW_SHOWMINNOACTIVE, SW_SHOWNOACTIVATE,
        SetForegroundWindow, SetLayeredWindowAttributes, SetWindowLongPtrW, SetWindowPlacement,
        ShowWindow, WINDOW_EX_STYLE, WINDOWPLACEMENT, WS_EX_LAYERED, WS_EX_TRANSPARENT, WS_POPUP,
        WS_VISIBLE,
    };
    use windows::core::PCWSTR;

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
                    .expect("create guard fixture window")
                }
            };
            let keeper = make("guard fixture keeper", 40, 40, 240, 140);
            let hwnd = make(title, 140, 140, 360, 220);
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
    }

    impl Drop for Fixture {
        fn drop(&mut self) {
            unsafe {
                let _ = DestroyWindow(self.hwnd);
                let _ = DestroyWindow(self.keeper);
            }
        }
    }

    fn create_shared_table() -> (HANDLE, MEMORY_MAPPED_VIEW_ADDRESS, *mut PreviewLeaseStore) {
        let size = size_of::<PreviewLeaseStore>();
        unsafe {
            let mapping = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                size as u32,
                PCWSTR::null(),
            )
            .expect("create lease section");
            let view = MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, size);
            assert!(!view.Value.is_null());
            let store = view.Value as *mut PreviewLeaseStore;
            std::ptr::write_bytes(store as *mut u8, 0, size);
            let pid = GetCurrentProcessId();
            let start = macdesk_preview_lease::recovery::process_start_time(pid).unwrap();
            (*store).init(pid, start);
            (mapping, view, store)
        }
    }

    /// Builds a lease for a fixture window restored in place at alpha 0, the state left
    /// behind by `begin_offscreen_preview` right before a parent crash.
    unsafe fn hidden_fixture_lease(
        fixture: &Fixture,
        store: &mut PreviewLeaseStore,
    ) -> (LeasePlacement, isize) {
        unsafe {
            let hwnd = fixture.hwnd;
            let mut original = WINDOWPLACEMENT {
                length: size_of::<WINDOWPLACEMENT>() as u32,
                ..Default::default()
            };
            GetWindowPlacement(hwnd, &mut original).expect("fixture placement");
            let original_exstyle = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            let hidden_bits = (WS_EX_LAYERED.0 | WS_EX_TRANSPARENT.0) as isize;
            assert_eq!(original_exstyle & hidden_bits, 0);
            let pid = GetCurrentProcessId();
            let start = macdesk_preview_lease::recovery::process_start_time(pid).unwrap();
            let placement = LeasePlacement::from_window_placement(&original);
            store
                .publish_lease(
                    hwnd.0 as usize as u64,
                    pid,
                    start,
                    placement,
                    original_exstyle as i64,
                )
                .expect("publish lease");

            SetWindowLongPtrW(hwnd, GWL_EXSTYLE, original_exstyle | hidden_bits);
            SetLayeredWindowAttributes(hwnd, COLORREF(0), 0, LWA_ALPHA).expect("alpha 0");
            let mut placement_on_screen = original;
            placement_on_screen.showCmd = SW_SHOWNOACTIVATE.0 as u32;
            placement_on_screen.flags.0 = 0;
            SetWindowPlacement(hwnd, &placement_on_screen).expect("restore in place");
            let deadline = Instant::now() + Duration::from_secs(1);
            while IsIconic(hwnd).as_bool() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(5));
            }
            assert!(
                !IsIconic(hwnd).as_bool(),
                "fixture must be restored in place"
            );
            (placement, original_exstyle)
        }
    }

    #[test]
    fn maps_shared_table_marks_ready_and_restores_fixture_lease() {
        let fixture = Fixture::new("guard mapped lease fixture");
        let (mapping_raw, parent_view, store) = create_shared_table();
        let (placement, original_exstyle) = unsafe { hidden_fixture_lease(&fixture, &mut *store) };
        assert!(placement.normal_position.right > placement.normal_position.left);
        let pid = unsafe { GetCurrentProcessId() };

        let mut mapped = unsafe { MappedLeaseStore::from_inherited_handle(mapping_raw.0 as usize) }
            .expect("guard maps parent's shared table");
        mapped.mark_ready(pid);
        assert!(unsafe { (*store).header.guard_is_ready() });
        assert_eq!(unsafe { (*store).header.guard_pid }, pid);
        let snapshot: PreviewLeaseSlot =
            unsafe { (*store).slots[0].snapshot() }.expect("lease active");
        assert_eq!(snapshot.hwnd, fixture.hwnd.0 as usize as u64);

        let resolved = mapped.drain();
        assert_eq!(resolved, 1, "guard drain resolves the active lease");
        unsafe {
            assert!(
                IsIconic(fixture.hwnd).as_bool(),
                "guard must minimize fixture"
            );
            assert_eq!(
                GetWindowLongPtrW(fixture.hwnd, GWL_EXSTYLE),
                original_exstyle
            );
            assert!((*store).slots[0].snapshot().is_none(), "slot cleared");

            // Hidden style and alpha 0 are really gone.
            let mut alpha = 255u8;
            let mut flags = LAYERED_WINDOW_ATTRIBUTES_FLAGS(0);
            let _ =
                GetLayeredWindowAttributes(fixture.hwnd, None, Some(&mut alpha), Some(&mut flags));
            assert_eq!(alpha, 255);

            let _ = UnmapViewOfFile(parent_view);
        }
    }

    #[test]
    fn rejects_uninitialised_or_foreign_shared_table() {
        let size = size_of::<PreviewLeaseStore>();
        unsafe {
            let raw = CreateFileMappingW(
                INVALID_HANDLE_VALUE,
                None,
                PAGE_READWRITE,
                0,
                size as u32,
                PCWSTR::null(),
            )
            .expect("create blank section");
            // The guard helper consumes/closes `raw`; do not close it again.
            assert!(MappedLeaseStore::from_inherited_handle(raw.0 as usize).is_none());
        }
    }
}
