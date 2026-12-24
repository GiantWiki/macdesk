//! Fixed-layout shared-memory protocol for hidden offscreen preview leases.
//!
//! `macdesk.exe` creates a small pagefile-backed section, passes the inheritable mapping
//! handle to `macdesk-guard.exe`, and records every hidden-in-place preview lease in the
//! table *before* it makes the target window transparent and on-screen. The parent dies:
//! the guard (which already outlives it) validates each slot and restores the original
//! minimized placement and extended style. The parent also mirrors each live record to an
//! atomically replaced file in its data directory, so if both processes die (or the guard
//! never started) the next MacDesk launch can validate and restore still-matching windows.
//!
//! Writers publish a slot by writing the payload first and atomically setting
//! `state = ACTIVE` last. Readers load `state` with acquire ordering and verify the magic
//! plus an FNV-1a checksum over the payload, so a process killed mid-update leaves either
//! an empty slot or a rejected torn record, never a record that restores a wrong window.
//!
//! Bump [`STORE_VERSION`] on any layout change; both binaries are shipped together.

use std::mem::size_of;
use std::sync::atomic::{AtomicU32, Ordering, fence};
use serde::{Deserialize, Serialize};

pub mod persist;
pub mod recovery;

pub const STORE_MAGIC: u32 = 0x4D44_5056;
pub const STORE_VERSION: u32 = 1;
pub const STORE_SLOT_COUNT: usize = 64;

pub const SLOT_MAGIC: u32 = 0x4D44_534C;
pub const SLOT_STATE_EMPTY: u32 = 0;
pub const SLOT_STATE_ACTIVE: u32 = 1;

pub const STORE_READY_NONE: u32 = 0;
pub const STORE_READY_READY: u32 = 1;

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeasePoint {
    pub x: i32,
    pub y: i32,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseRect {
    pub left: i32,
    pub top: i32,
    pub right: i32,
    pub bottom: i32,
}

/// Mirror of `WINDOWPLACEMENT` without a dependency on the `windows` crate in the data layout.
#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeasePlacement {
    pub length: u32,
    pub flags: u32,
    pub show_cmd: u32,
    pub min_position: LeasePoint,
    pub max_position: LeasePoint,
    pub normal_position: LeaseRect,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreviewLeaseSlot {
    pub state: u32,
    pub magic: u32,
    pub seq: u32,
    pub reserved: u32,
    pub hwnd: u64,
    pub pid: u32,
    pub reserved2: u32,
    pub process_start_time: u64,
    pub placement: LeasePlacement,
    pub original_exstyle: i64,
    pub checksum: u64,
}

/// The window-scoped part of a lease, shared by the in-memory slot and the on-disk copy.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LeaseRecord {
    pub hwnd: u64,
    pub pid: u32,
    pub process_start_time: u64,
    pub placement: LeasePlacement,
    pub original_exstyle: i64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PreviewLeaseHeader {
    pub magic: u32,
    pub version: u32,
    pub struct_size: u32,
    pub slot_count: u32,
    pub guard_ready: u32,
    pub guard_pid: u32,
    pub reserved: u32,
    pub owner_pid: u32,
    pub reserved2: u32,
    pub publish_seq: u32,
    pub reserved3: u32,
    pub owner_start_time: u64,
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct PreviewLeaseStore {
    pub header: PreviewLeaseHeader,
    pub slots: [PreviewLeaseSlot; STORE_SLOT_COUNT],
}

impl Default for PreviewLeaseStore {
    fn default() -> Self {
        Self {
            header: PreviewLeaseHeader::default(),
            slots: [PreviewLeaseSlot::default(); STORE_SLOT_COUNT],
        }
    }
}

const FNV_OFFSET: u64 = 0xcbf2_9ce4_8422_2325;
const FNV_PRIME: u64 = 0x0000_0100_0000_01b3;

fn fnv_u32(mut hash: u64, value: u32) -> u64 {
    for byte in value.to_le_bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

fn fnv_u64(mut hash: u64, value: u64) -> u64 {
    for byte in value.to_le_bytes() {
        hash ^= byte as u64;
        hash = hash.wrapping_mul(FNV_PRIME);
    }
    hash
}

impl LeasePlacement {
    pub fn from_window_placement(
        placement: &windows::Win32::UI::WindowsAndMessaging::WINDOWPLACEMENT,
    ) -> Self {
        Self {
            length: placement.length,
            flags: placement.flags.0,
            show_cmd: placement.showCmd,
            min_position: LeasePoint {
                x: placement.ptMinPosition.x,
                y: placement.ptMinPosition.y,
            },
            max_position: LeasePoint {
                x: placement.ptMaxPosition.x,
                y: placement.ptMaxPosition.y,
            },
            normal_position: LeaseRect {
                left: placement.rcNormalPosition.left,
                top: placement.rcNormalPosition.top,
                right: placement.rcNormalPosition.right,
                bottom: placement.rcNormalPosition.bottom,
            },
        }
    }

    pub fn to_window_placement(&self) -> windows::Win32::UI::WindowsAndMessaging::WINDOWPLACEMENT {
        use windows::Win32::Foundation::{POINT, RECT};
        use windows::Win32::UI::WindowsAndMessaging::{WINDOWPLACEMENT, WINDOWPLACEMENT_FLAGS};
        WINDOWPLACEMENT {
            length: self.length,
            flags: WINDOWPLACEMENT_FLAGS(self.flags),
            showCmd: self.show_cmd,
            ptMinPosition: POINT {
                x: self.min_position.x,
                y: self.min_position.y,
            },
            ptMaxPosition: POINT {
                x: self.max_position.x,
                y: self.max_position.y,
            },
            rcNormalPosition: RECT {
                left: self.normal_position.left,
                top: self.normal_position.top,
                right: self.normal_position.right,
                bottom: self.normal_position.bottom,
            },
        }
    }
}

impl PreviewLeaseSlot {
    fn state_atomic(&self) -> &AtomicU32 {
        // `state` is a plain `u32` at offset 0 of a `#[repr(C)]` struct aligned to 8,
        // and is only ever read/written through this atomic view.
        unsafe { &*(std::ptr::addr_of!(self.state) as *const AtomicU32) }
    }

    pub fn compute_checksum(&self) -> u64 {
        let mut h = FNV_OFFSET;
        h = fnv_u32(h, self.magic);
        h = fnv_u32(h, self.seq);
        h = fnv_u64(h, self.hwnd);
        h = fnv_u32(h, self.pid);
        h = fnv_u64(h, self.process_start_time);
        h = fnv_u32(h, self.placement.length);
        h = fnv_u32(h, self.placement.flags);
        h = fnv_u32(h, self.placement.show_cmd);
        h = fnv_u32(h, self.placement.min_position.x as u32);
        h = fnv_u32(h, self.placement.min_position.y as u32);
        h = fnv_u32(h, self.placement.max_position.x as u32);
        h = fnv_u32(h, self.placement.max_position.y as u32);
        h = fnv_u32(h, self.placement.normal_position.left as u32);
        h = fnv_u32(h, self.placement.normal_position.top as u32);
        h = fnv_u32(h, self.placement.normal_position.right as u32);
        h = fnv_u32(h, self.placement.normal_position.bottom as u32);
        fnv_u64(h, self.original_exstyle as u64)
    }

    pub fn is_valid_snapshot(&self) -> bool {
        self.magic == SLOT_MAGIC && self.checksum == self.compute_checksum()
    }

    pub fn record(&self) -> LeaseRecord {
        LeaseRecord {
            hwnd: self.hwnd,
            pid: self.pid,
            process_start_time: self.process_start_time,
            placement: self.placement,
            original_exstyle: self.original_exstyle,
        }
    }

    /// Atomically takes a validated snapshot of an active slot.
    pub fn snapshot(&self) -> Option<Self> {
        if self.state_atomic().load(Ordering::Acquire) != SLOT_STATE_ACTIVE {
            return None;
        }
        fence(Ordering::Acquire);
        let copy = *self;
        copy.is_valid_snapshot().then_some(copy)
    }

    pub fn clear_active(&mut self) {
        self.state_atomic()
            .store(SLOT_STATE_EMPTY, Ordering::Release);
    }

    /// Writes the payload with `state = EMPTY`, then publishes it by storing `ACTIVE` last.
    pub fn publish(
        &mut self,
        seq: u32,
        hwnd: u64,
        pid: u32,
        process_start_time: u64,
        placement: LeasePlacement,
        original_exstyle: i64,
    ) {
        self.clear_active();
        self.magic = SLOT_MAGIC;
        self.seq = seq;
        self.reserved = 0;
        self.hwnd = hwnd;
        self.pid = pid;
        self.reserved2 = 0;
        self.process_start_time = process_start_time;
        self.placement = placement;
        self.original_exstyle = original_exstyle;
        self.checksum = 0;
        self.checksum = self.compute_checksum();
        fence(Ordering::Release);
        self.state_atomic()
            .store(SLOT_STATE_ACTIVE, Ordering::Release);
    }
}

impl PreviewLeaseHeader {
    fn guard_ready_atomic(&self) -> &AtomicU32 {
        unsafe { &*(std::ptr::addr_of!(self.guard_ready) as *const AtomicU32) }
    }

    fn publish_seq_atomic(&self) -> &AtomicU32 {
        unsafe { &*(std::ptr::addr_of!(self.publish_seq) as *const AtomicU32) }
    }

    pub fn layout_compatible(&self) -> bool {
        self.magic == STORE_MAGIC
            && self.version == STORE_VERSION
            && self.struct_size == size_of::<PreviewLeaseStore>() as u32
            && self.slot_count == STORE_SLOT_COUNT as u32
    }

    /// True once the guard has mapped and validated this exact table layout.
    pub fn guard_is_ready(&self) -> bool {
        self.layout_compatible()
            && self.guard_ready_atomic().load(Ordering::Acquire) == STORE_READY_READY
    }

    /// Called only by the guard after it successfully mapped the shared section.
    pub fn mark_guard_ready(&self, guard_pid: u32) {
        if !self.layout_compatible() {
            return;
        }
        unsafe {
            (std::ptr::addr_of!(self.guard_pid) as *mut u32).write(guard_pid);
        }
        fence(Ordering::Release);
        self.guard_ready_atomic()
            .store(STORE_READY_READY, Ordering::Release);
    }
}

impl PreviewLeaseStore {
    /// Initialises the header and clears every slot. `memory` must be zeroed or writable.
    pub fn init(&mut self, owner_pid: u32, owner_start_time: u64) {
        self.header = PreviewLeaseHeader {
            magic: STORE_MAGIC,
            version: STORE_VERSION,
            struct_size: size_of::<Self>() as u32,
            slot_count: STORE_SLOT_COUNT as u32,
            owner_pid,
            owner_start_time,
            ..Default::default()
        };
        for slot in &mut self.slots {
            *slot = PreviewLeaseSlot::default();
        }
        fence(Ordering::Release);
    }

    /// Publishes a lease in the first free slot and returns its index. Never overwrites an
    /// active, valid lease, so the table can hold `STORE_SLOT_COUNT` simultaneous previews.
    pub fn publish_lease(
        &mut self,
        hwnd: u64,
        pid: u32,
        process_start_time: u64,
        placement: LeasePlacement,
        original_exstyle: i64,
    ) -> Option<usize> {
        if !self.header.layout_compatible() {
            return None;
        }
        let index = self
            .slots
            .iter()
            .position(|slot| slot.snapshot().is_none())?;
        let seq = self
            .header
            .publish_seq_atomic()
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        self.slots[index].publish(
            seq,
            hwnd,
            pid,
            process_start_time,
            placement,
            original_exstyle,
        );
        Some(index)
    }

    /// Clears the slot only if it still belongs to `hwnd`, keeping double-clear harmless.
    pub fn clear_slot_for_hwnd(&mut self, index: usize, hwnd: u64) {
        if let Some(slot) = self.slots.get_mut(index) {
            if slot.magic == SLOT_MAGIC && slot.hwnd == hwnd {
                slot.clear_active();
            }
        }
    }

    pub fn active_slots(&self) -> impl Iterator<Item = (usize, PreviewLeaseSlot)> + '_ {
        self.slots
            .iter()
            .enumerate()
            .filter_map(|(index, slot)| slot.snapshot().map(|lease| (index, lease)))
    }
}

const _: () = assert!(size_of::<PreviewLeaseStore>() <= 8192);
const _: () = assert!(size_of::<PreviewLeaseSlot>() == 104);
const _: () = assert!(std::mem::offset_of!(PreviewLeaseSlot, state) == 0);

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_placement() -> LeasePlacement {
        LeasePlacement {
            length: size_of::<LeasePlacement>() as u32,
            flags: 1,
            show_cmd: 2,
            min_position: LeasePoint { x: 10, y: 20 },
            max_position: LeasePoint { x: -10, y: -10 },
            normal_position: LeaseRect {
                left: 100,
                top: 100,
                right: 900,
                bottom: 700,
            },
        }
    }

    #[test]
    fn layout_matches_win32_window_placement_and_fits_one_page() {
        use windows::Win32::UI::WindowsAndMessaging::WINDOWPLACEMENT;
        assert_eq!(size_of::<LeasePlacement>(), size_of::<WINDOWPLACEMENT>());
        assert_eq!(size_of::<LeasePlacement>(), 44);
        assert!(size_of::<PreviewLeaseStore>() <= 8192);
        assert_eq!(size_of::<PreviewLeaseSlot>(), 104);
    }

    #[test]
    fn placement_round_trips_through_win32_layout() {
        let raw = LeasePlacement {
            length: 44,
            flags: 2,
            show_cmd: 7,
            min_position: LeasePoint { x: -1, y: 2 },
            max_position: LeasePoint { x: 3, y: -4 },
            normal_position: LeaseRect {
                left: 5,
                top: 6,
                right: 7,
                bottom: 8,
            },
        };
        let converted = raw.to_window_placement();
        assert_eq!(LeasePlacement::from_window_placement(&converted), raw);
    }

    #[test]
    fn slot_lifecycle_publishes_payload_before_active_state() {
        let mut slot = PreviewLeaseSlot::default();
        assert!(slot.snapshot().is_none());

        slot.clear_active();
        slot.magic = SLOT_MAGIC;
        slot.seq = 7;
        slot.hwnd = 0x1234;
        slot.pid = 42;
        slot.process_start_time = 99;
        slot.placement = sample_placement();
        slot.original_exstyle = 0x10;
        slot.checksum = slot.compute_checksum();
        // Payload complete but ACTIVE not stored yet: a reader sees an empty slot.
        assert!(slot.snapshot().is_none());
        slot.state_atomic()
            .store(SLOT_STATE_ACTIVE, Ordering::Release);

        let snap = slot.snapshot().expect("valid active slot");
        assert_eq!(snap.hwnd, 0x1234);
        assert_eq!(snap.pid, 42);
        assert_eq!(snap.placement, sample_placement());
        assert_eq!(snap.original_exstyle, 0x10);

        slot.clear_active();
        assert!(slot.snapshot().is_none());
    }

    #[test]
    fn torn_or_corrupted_payload_is_rejected() {
        let mut slot = PreviewLeaseSlot::default();
        slot.publish(3, 0xABCD, 5, 123456, sample_placement(), 0x40);
        assert!(slot.snapshot().is_some());

        let mut torn = slot;
        torn.pid ^= 1;
        assert!(
            torn.snapshot().is_none(),
            "checksum mismatch must be rejected"
        );

        let mut stale_magic = slot;
        stale_magic.magic = 0;
        assert!(stale_magic.snapshot().is_none());

        let mut wrong_exstyle = slot;
        wrong_exstyle.original_exstyle ^= 0x20;
        assert!(wrong_exstyle.snapshot().is_none());
    }

    #[test]
    fn store_tracks_slots_without_overwriting_active_leases() {
        let mut store = Box::new(PreviewLeaseStore::default());
        store.init(100, 777);
        assert!(store.header.layout_compatible());
        assert!(!store.header.guard_is_ready());

        store.header.mark_guard_ready(200);
        assert!(store.header.guard_is_ready());
        assert_eq!(store.header.guard_pid, 200);

        let first = store
            .publish_lease(0x1111, 10, 1000, sample_placement(), 0x10)
            .unwrap();
        let second = store
            .publish_lease(0x2222, 20, 2000, sample_placement(), 0x20)
            .unwrap();
        assert_ne!(first, second);
        assert_eq!(store.active_slots().count(), 2);
        assert_eq!(store.slots[first].snapshot().unwrap().hwnd, 0x1111);
        assert_eq!(store.slots[second].snapshot().unwrap().hwnd, 0x2222);

        // Clearing with the wrong hwnd does not release the lease.
        store.clear_slot_for_hwnd(first, 0x9999);
        assert!(store.slots[first].snapshot().is_some());
        store.clear_slot_for_hwnd(first, 0x1111);
        assert!(store.slots[first].snapshot().is_none());
        assert_eq!(store.active_slots().count(), 1);

        // Reuses the freed slot and never exceeds the fixed capacity.
        let again = store
            .publish_lease(0x3333, 30, 3000, sample_placement(), 0x30)
            .unwrap();
        assert_eq!(again, first);
    }

    #[test]
    fn full_table_fails_closed_without_overwriting_active_slots() {
        let mut store = Box::new(PreviewLeaseStore::default());
        store.init(1, 2);
        for i in 0..STORE_SLOT_COUNT {
            assert!(
                store
                    .publish_lease(0x1000 + i as u64, 1, 2, sample_placement(), 0)
                    .is_some()
            );
        }
        assert!(
            store
                .publish_lease(0xFFFF, 1, 2, sample_placement(), 0)
                .is_none()
        );
        assert_eq!(store.active_slots().count(), STORE_SLOT_COUNT);
    }

    #[test]
    fn incompatible_header_is_not_ready() {
        let mut store = Box::new(PreviewLeaseStore::default());
        store.init(1, 2);
        assert!(!store.header.guard_is_ready(), "guard has not mapped yet");
        store.header.mark_guard_ready(9);
        assert!(store.header.guard_is_ready());
        let mut wrong = store.header;
        wrong.version += 1;
        assert!(!wrong.layout_compatible());
        assert!(!wrong.guard_is_ready());
    }
}
