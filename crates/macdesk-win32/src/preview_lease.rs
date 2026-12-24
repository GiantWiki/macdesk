//! Parent-side access to the pagefile-backed preview lease table shared with
//! `macdesk-guard.exe` (see `macdesk-preview-lease` for the protocol).
//!
//! The mapping is created before the guard is spawned and its inheritable handle is
//! passed as `--lease-handle`. `begin_offscreen_preview` fails closed while no store is
//! installed, while the guard has not marked the table ready, or once the guard process
//! has exited: the hidden-in-place restore must never run without a crash restorer.

use macdesk_preview_lease::persist;
use macdesk_preview_lease::recovery::process_start_time;
use macdesk_preview_lease::{LeasePlacement, LeaseRecord, PreviewLeaseStore};
use parking_lot::RwLock;
use std::mem::size_of;
use std::path::{Path, PathBuf};
use std::ptr;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{
    CloseHandle, DUPLICATE_HANDLE_OPTIONS, DuplicateHandle, HANDLE, INVALID_HANDLE_VALUE,
    WAIT_TIMEOUT,
};
use windows::Win32::Security::SECURITY_ATTRIBUTES;
use windows::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_ALL_ACCESS, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};
use windows::Win32::System::Threading::{
    GetCurrentProcess, GetCurrentProcessId, OpenProcess, PROCESS_SYNCHRONIZE, WaitForSingleObject,
};
use windows::Win32::UI::WindowsAndMessaging::WINDOWPLACEMENT;
use windows::core::{BOOL, PCWSTR};

static PROCESS_STORE: RwLock<Option<ProcessLeaseStore>> = RwLock::new(None);
/// Data directory used for the durable lease mirror (`preview-leases.json`).
static DATA_DIR: RwLock<Option<PathBuf>> = RwLock::new(None);

/// Startup sweep may retry a transient restore failure briefly. Keeping the record is safe:
/// the next launch sees either our hidden signature and retries, or a repaired window and
/// drops it untouched.
const DURABLE_RECOVERY_BUDGET: Duration = Duration::from_millis(400);

struct ProcessLeaseStore {
    mapping: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    store: *mut PreviewLeaseStore,
    guard_proc: HANDLE,
}

// The shared table is synchronised with atomics and serialised inside this process by the
// lease operation lock in `window_preview`; the guard only touches it after we die.
unsafe impl Send for ProcessLeaseStore {}
unsafe impl Sync for ProcessLeaseStore {}

impl Drop for ProcessLeaseStore {
    fn drop(&mut self) {
        unsafe {
            let _ = CloseHandle(self.guard_proc);
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.mapping);
        }
    }
}

impl ProcessLeaseStore {
    fn available(&self) -> bool {
        unsafe {
            (*self.store).header.guard_is_ready()
                && WaitForSingleObject(self.guard_proc, 0) == WAIT_TIMEOUT
        }
    }
}

/// Owns a freshly mapped lease table until it is activated into the process-wide store.
/// Dropping without calling [`install_in_process`] leaks the view, so callers must call
/// [`release`] on failure paths (spawn and activation paths do).
pub(crate) struct LeaseMapping {
    mapping: HANDLE,
    view: MEMORY_MAPPED_VIEW_ADDRESS,
    store: *mut PreviewLeaseStore,
}

impl LeaseMapping {
    pub(crate) fn raw_handle(&self) -> isize {
        self.mapping.0 as isize
    }

    pub(crate) fn release(self) {
        unsafe {
            let _ = UnmapViewOfFile(self.view);
            let _ = CloseHandle(self.mapping);
        }
    }

    /// Waits until the guard marks the inherited table ready. Fails if the child exits or
    /// the deadline passes; the caller must then treat crash-protected previews as unavailable.
    pub(crate) fn wait_until_ready(
        &self,
        timeout: Duration,
        mut guard_alive: impl FnMut() -> bool,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        loop {
            if unsafe { (*self.store).header.guard_is_ready() } {
                return guard_alive();
            }
            if !guard_alive() || Instant::now() >= deadline {
                return false;
            }
            std::thread::sleep(Duration::from_millis(5));
        }
    }
}

fn create_mapping(inheritable: bool) -> Option<LeaseMapping> {
    let size = size_of::<PreviewLeaseStore>();
    unsafe {
        let sa = SECURITY_ATTRIBUTES {
            nLength: size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: ptr::null_mut(),
            bInheritHandle: BOOL(i32::from(inheritable)),
        };
        let sa_ptr = if inheritable {
            Some(&sa as *const _)
        } else {
            None
        };
        let mapping = CreateFileMappingW(
            INVALID_HANDLE_VALUE,
            sa_ptr,
            PAGE_READWRITE,
            0,
            size as u32,
            PCWSTR::null(),
        )
        .ok()?;
        let view = MapViewOfFile(mapping, FILE_MAP_ALL_ACCESS, 0, 0, size);
        if view.Value.is_null() {
            let _ = CloseHandle(mapping);
            return None;
        }
        let store = view.Value as *mut PreviewLeaseStore;
        ptr::write_bytes(store as *mut u8, 0, size);
        let owner_pid = GetCurrentProcessId();
        let Some(owner_start) = process_start_time(owner_pid) else {
            let _ = UnmapViewOfFile(view);
            let _ = CloseHandle(mapping);
            return None;
        };
        (*store).init(owner_pid, owner_start);
        Some(LeaseMapping {
            mapping,
            view,
            store,
        })
    }
}

/// Creates the inheritable shared section to pass to the guard at startup.
pub(crate) fn create_inheritable_store() -> Option<LeaseMapping> {
    create_mapping(true)
}

/// Opens a synchronize handle to the guard and installs the table as the process store.
pub(crate) fn activate_process_store(mapping: LeaseMapping, guard_pid: u32) -> bool {
    if guard_pid == 0 {
        mapping.release();
        return false;
    }
    let guard_proc = match unsafe { OpenProcess(PROCESS_SYNCHRONIZE, false, guard_pid) } {
        Ok(handle) => handle,
        Err(_) => {
            mapping.release();
            return false;
        }
    };
    let LeaseMapping {
        mapping: map_handle,
        view,
        store,
    } = mapping;
    let state = ProcessLeaseStore {
        mapping: map_handle,
        view,
        store,
        guard_proc,
    };
    let mut slot = PROCESS_STORE.write();
    if slot.is_some() {
        return true;
    }
    *slot = Some(state);
    true
}

/// Installs an in-process lease table for isolated test runs (`--smoke-test`, `--bench-dock`).
///
/// This is NOT crash-safe: the "guard" is a duplicate handle of the current process, so it
/// disappears together with the process. Production startup always uses the real
/// `macdesk-guard.exe` handshake in [`crate::osd_suppress::CrashGuardHandle::spawn`].
pub fn install_test_harness() -> bool {
    if PROCESS_STORE.read().is_some() {
        return true;
    }
    if DATA_DIR.read().is_none() {
        *DATA_DIR.write() = Some(
            std::env::temp_dir()
                .join(format!("macdesk-preview-lease-test-{}", std::process::id())),
        );
    }
    let Some(mapping) = create_mapping(false) else {
        return false;
    };
    unsafe {
        // The current-process handle becomes signaled only when this process exits; it
        // stands in for the real guard's process handle during liveness checks.
        let current = GetCurrentProcess();
        let mut guard_proc = HANDLE::default();
        if DuplicateHandle(
            current,
            current,
            current,
            &mut guard_proc,
            PROCESS_SYNCHRONIZE.0,
            false,
            DUPLICATE_HANDLE_OPTIONS(0),
        )
        .is_err()
        {
            mapping.release();
            return false;
        }
        (*mapping.store)
            .header
            .mark_guard_ready(GetCurrentProcessId());
        let LeaseMapping {
            mapping: map_handle,
            view,
            store,
        } = mapping;
        let state = ProcessLeaseStore {
            mapping: map_handle,
            view,
            store,
            guard_proc,
        };
        let mut slot = PROCESS_STORE.write();
        if slot.is_some() {
            return true;
        }
        *slot = Some(state);
        true
    }
}

pub(crate) fn store_available() -> bool {
    let guard = PROCESS_STORE.read();
    guard.as_ref().is_some_and(ProcessLeaseStore::available)
}

/// Configures the data directory where every live lease is mirrored synchronously.
pub(crate) fn set_data_dir(dir: &Path) {
    *DATA_DIR.write() = Some(dir.to_path_buf());
}

pub(crate) fn data_dir() -> Option<PathBuf> {
    DATA_DIR.read().clone()
}

/// Runs the next-launch cleanup for records left by a previous process.
pub(crate) fn recover_persisted_previews() -> persist::RecoverySummary {
    match data_dir() {
        Some(dir) => persist::recover_persisted_leases(&dir, DURABLE_RECOVERY_BUDGET),
        None => persist::RecoverySummary::default(),
    }
}

fn clear_shared_slot(index: usize, hwnd_id: isize) {
    let guard = PROCESS_STORE.read();
    if let Some(state) = guard.as_ref() {
        unsafe {
            (*state.store).clear_slot_for_hwnd(index, hwnd_id as usize as u64);
        }
    }
}

/// Records a lease in the shared table and the durable data-directory mirror *before* the
/// caller mutates the window. Returns `None` (fail closed) when either record cannot be
/// written, so no window is made transparent without both a guard and an on-disk trail.
pub(crate) fn publish_lease(
    hwnd_id: isize,
    pid: u32,
    process_start_time: u64,
    placement: &WINDOWPLACEMENT,
    original_exstyle: isize,
) -> Option<usize> {
    let placement = LeasePlacement::from_window_placement(placement);
    let index = {
        let guard = PROCESS_STORE.read();
        let state = guard.as_ref()?;
        if !state.available() {
            return None;
        }
        unsafe {
            (*state.store).publish_lease(
                hwnd_id as usize as u64,
                pid,
                process_start_time,
                placement,
                original_exstyle as i64,
            )
        }
    }?;
    // Re-check after writing: if the guard disappeared in that window, clear the record
    // and refuse to mutate the target window unprotected.
    if !store_available() {
        clear_shared_slot(index, hwnd_id);
        return None;
    }
    let Some(dir) = data_dir() else {
        clear_shared_slot(index, hwnd_id);
        return None;
    };
    let record = LeaseRecord {
        hwnd: hwnd_id as usize as u64,
        pid,
        process_start_time,
        placement,
        original_exstyle: original_exstyle as i64,
    };
    if persist::add_lease(&dir, record).is_err() {
        clear_shared_slot(index, hwnd_id);
        return None;
    }
    Some(index)
}

/// Clears one shared slot only after a verified restore/forget (or when dropping a lease
/// whose window no longer exists or was reused), and removes its durable mirror.
pub(crate) fn clear_lease(index: usize, hwnd_id: isize) {
    clear_shared_slot(index, hwnd_id);
    if let Some(dir) = data_dir() {
        let _ = persist::remove_lease(&dir, hwnd_id as usize as u64);
    }
}

#[cfg(test)]
pub(crate) fn uninstall_for_test() {
    let mut guard = PROCESS_STORE.write();
    if let Some(state) = guard.take() {
        drop(state);
    }
    *DATA_DIR.write() = None;
}

#[cfg(test)]
pub(crate) fn with_store_for_test<R>(f: impl FnOnce(&mut PreviewLeaseStore) -> R) -> Option<R> {
    let guard = PROCESS_STORE.read();
    let state = guard.as_ref()?;
    Some(unsafe { f(&mut *state.store) })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn readiness_handshake_fails_closed_until_guard_marks_table_ready() {
        let mapping = create_inheritable_store().expect("create shared lease mapping");
        assert!(
            !mapping.wait_until_ready(Duration::from_millis(20), || true),
            "an unmapped/unready guard must not make previews available"
        );
        unsafe {
            (*mapping.store).header.mark_guard_ready(4242);
        }
        assert!(mapping.wait_until_ready(Duration::from_millis(50), || true));
        assert!(
            !mapping.wait_until_ready(Duration::from_millis(50), || false),
            "a ready table with a dead guard process must fail closed"
        );
        assert_eq!(unsafe { (*mapping.store).header.guard_pid }, 4242);
        mapping.release();
    }

    #[test]
    fn activating_a_store_requires_a_real_guard_process() {
        let mapping = create_inheritable_store().expect("create shared lease mapping");
        assert!(!activate_process_store(mapping, 0));
    }
}
