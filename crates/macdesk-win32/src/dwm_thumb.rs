use crate::util::hwnd_from_isize;
use macdesk_core::dock_metrics::ScreenRect;
use std::collections::HashMap;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, RECT, SIZE};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DwmQueryThumbnailSourceSize, DwmRegisterThumbnail,
    DwmUnregisterThumbnail, DwmUpdateThumbnailProperties, DWMWA_EXTENDED_FRAME_BOUNDS,
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE,
    DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic};

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ThumbSlot {
    pub src_hwnd: isize,
    pub dst_rect: ScreenRect,
    /// Optional normalized source crop `(x0, y0, x1, y1)` in `[0.0, 1.0]` for Cockpit `自定景框`!
    pub src_crop: Option<(f32, f32, f32, f32)>,
    /// Stage Wall live cards cover their whole viewport (aspect-fill by cropping the source).
    /// Dock hover previews and `sync_slots` callers keep aspect-fit (`false`).
    pub cover: bool,
}

#[derive(Debug, Clone)]
struct SourceGeometry {
    source_size: Option<SIZE>,
    /// Outer `None` = not queried yet for this cache entry; inner `None` = window had no
    /// usable extended frame (minimized or DWM query failed), so use the full source.
    visible_frame: Option<Option<RECT>>,
    at: Instant,
}

#[derive(Debug, Clone)]
struct CachedThumb {
    handle: isize,
    last_dst: Option<(i32, i32, i32, i32)>,
    last_src: Option<(i32, i32, i32, i32)>,
    /// Set by `invalidate_geometry` so the next sync re-pushes thumbnail properties even when
    /// the newly measured geometry happens to equal the last applied one.
    force_update: bool,
    /// `DwmQueryThumbnailSourceSize` + `visible_frame_source_rect` cross-process geometry.
    /// Cached per live thumbnail so moving/resizing slots does not repeat those queries.
    geometry: Option<SourceGeometry>,
}

/// Hardware-composited DWM live window thumbnail manager for Dock hover previews & Stage Wall Cockpit.
#[derive(Default)]
pub struct DwmThumbManager {
    thumbs: HashMap<isize, CachedThumb>, // src_hwnd -> CachedThumb
    /// Last fully-applied slot batch. Hover-only stage repaints re-enter with identical
    /// geometry; skip the cross-process DWM queries for a short window instead of
    /// re-querying every thumbnail at pointer-move cadence (measured ~0.7 ms per 8 slots).
    last_sync: Option<(isize, Vec<ThumbSlot>, Instant)>,
}

/// While a stage repaint stream is running (hover/drag), identical slots are re-synced
/// at most twice per second so source-size changes still self-heal quickly.
const SYNC_DEDUP_WINDOW: Duration = Duration::from_millis(500);
/// Source-size/border geometry is independent of the destination rectangle and crop. Keep it
/// briefly while slots move every frame; it expires quickly so window resizes still self-heal.
const SOURCE_GEOMETRY_TTL: Duration = Duration::from_millis(500);

fn sync_is_fresh(
    last: Option<&(isize, Vec<ThumbSlot>, Instant)>,
    dest_hwnd: isize,
    slots: &[ThumbSlot],
    now: Instant,
) -> bool {
    last.is_some_and(|(dest, previous, at)| {
        *dest == dest_hwnd
            && previous.as_slice() == slots
            && now.saturating_duration_since(*at) < SYNC_DEDUP_WINDOW
    })
}

fn source_geometry_fresh(
    geometry: Option<&SourceGeometry>,
    now: Instant,
    ttl: Duration,
) -> bool {
    geometry.is_some_and(|g| now.saturating_duration_since(g.at) < ttl)
}

/// DWM thumbnail source size is in physical pixels, just like `GetWindowRect` in this
/// per-monitor-DPI-aware process. During minimize/restore animation or while iconic, DWM can
/// briefly report a taskbar-icon-sized source that does not match the real window rectangle.
/// Reject that instead of computing a bogus crop/destination from it.
fn thumbnail_source_size_plausible(src: HWND, sz: SIZE) -> bool {
    if sz.cx <= 20 || sz.cy <= 20 {
        return false;
    }
    unsafe {
        let mut wr = RECT::default();
        if GetWindowRect(src, &mut wr).is_err() {
            return false;
        }
        let ww = (wr.right - wr.left).max(1);
        let wh = (wr.bottom - wr.top).max(1);
        sz.cx * 100 >= ww * 55
            && sz.cy * 100 >= wh * 55
            && sz.cx * 100 <= ww * 180
            && sz.cy * 100 <= wh * 180
    }
}

impl DwmThumbManager {
    pub fn is_live(&self, hwnd: isize) -> bool {
        self.thumbs.get(&hwnd).is_some_and(|entry| entry.last_dst.is_some())
    }

    /// Bounded diagnostic description of one registered thumbnail. Used by the Stage render
    /// diagnostics so a stuck geometry / stale registration can be identified from user logs.
    pub fn debug_entry(&self, hwnd: isize) -> String {
        let Some(entry) = self.thumbs.get(&hwnd) else {
            return "none".into();
        };
        // Query DWM's current source size live so logs are not limited to the cached `geometry`.
        let livesz = unsafe { DwmQueryThumbnailSourceSize(entry.handle).ok() }.map(|s| (s.cx, s.cy));
        let (sz, frame) = entry
            .geometry
            .as_ref()
            .map(|g| {
                (
                    g.source_size.map(|s| (s.cx, s.cy)),
                    g.visible_frame
                        .flatten()
                        .map(|r| (r.left, r.top, r.right, r.bottom)),
                )
            })
            .unwrap_or((None, None));
        format!(
            "live={} dst={:?} src={:?} sz={:?} livesz={:?} vis={:?} force={}",
            entry.last_dst.is_some(),
            entry.last_dst,
            entry.last_src,
            sz,
            livesz,
            frame,
            entry.force_update
        )
    }

    /// Live `DwmQueryThumbnailSourceSize` query (bypasses the geometry cache) for diagnostics.
    pub fn query_live_source_size(&self, hwnd: isize) -> Option<(i32, i32)> {
        let entry = self.thumbs.get(&hwnd)?;
        unsafe { DwmQueryThumbnailSourceSize(entry.handle).ok() }.map(|s| (s.cx, s.cy))
    }

    /// Drops every cached source geometry and forces the next `sync_slots_ex` to re-query DWM
    /// and re-apply the thumbnail properties. `is_live` stays true so a transient geometry
    /// refresh does not reset the auto-live lease wave budget.
    pub fn invalidate_geometry(&mut self) {
        self.last_sync = None;
        for entry in self.thumbs.values_mut() {
            entry.geometry = None;
            entry.force_update = true;
        }
    }

    /// Invalidates cached source geometry for one thumbnail only. Used right after an
    /// outgoing Stage hero is restored to its desktop placement: its still registered
    /// sidebar thumbnail must immediately re-query the restored source size instead of
    /// keeping hero-sized `rcSource` coordinates (which expose black bands).
    pub fn invalidate_source(&mut self, src_hwnd: isize) {
        self.last_sync = None;
        if let Some(entry) = self.thumbs.get_mut(&src_hwnd) {
            entry.geometry = None;
            entry.force_update = true;
        }
    }

    pub fn clear(&mut self) {
        self.last_sync = None;
        unsafe {
            for (_, entry) in self.thumbs.drain() {
                let _ = DwmUnregisterThumbnail(entry.handle);
            }
        }
    }

    pub fn sync_slots(&mut self, dest_hwnd: isize, slots: &[(isize, ScreenRect)]) {
        let wrapped: Vec<ThumbSlot> = slots
            .iter()
            .map(|&(src_hwnd, dst_rect)| ThumbSlot {
                src_hwnd,
                dst_rect,
                src_crop: None,
                cover: false,
            })
            .collect();
        self.sync_slots_ex(dest_hwnd, &wrapped);
    }

    /// Returns whether every slot's thumbnail geometry was applied successfully this pass.
    pub fn sync_slots_ex(&mut self, dest_hwnd: isize, slots: &[ThumbSlot]) -> bool {
        let now = Instant::now();
        if sync_is_fresh(self.last_sync.as_ref(), dest_hwnd, slots, now) {
            return true;
        }
        let dest = hwnd_from_isize(dest_hwnd);
        let live: std::collections::HashSet<isize> = slots.iter().map(|s| s.src_hwnd).collect();
        let mut all_ok = true;

        for slot in slots {
            let entry = match self.thumbs.get_mut(&slot.src_hwnd) {
                Some(existing) => existing,
                None => unsafe {
                    match DwmRegisterThumbnail(dest, hwnd_from_isize(slot.src_hwnd)) {
                        Ok(h) => self.thumbs.entry(slot.src_hwnd).or_insert(CachedThumb {
                            handle: h,
                            last_dst: None,
                            last_src: None,
                            force_update: false,
                            geometry: None,
                        }),
                        Err(_) => {
                            all_ok = false;
                            continue;
                        }
                    }
                },
            };
            let th = entry.handle;

            if !source_geometry_fresh(entry.geometry.as_ref(), now, SOURCE_GEOMETRY_TTL) {
                entry.geometry = Some(SourceGeometry {
                    source_size: unsafe { DwmQueryThumbnailSourceSize(th).ok() },
                    visible_frame: None,
                    at: now,
                });
            }
            let src_size = entry.geometry.as_ref().and_then(|g| g.source_size);
            if src_size.is_none() && entry.last_dst.is_some() {
                // A settle refresh ran before DWM could report the source size (restore still
                // in flight). Keep the geometry that is already applied instead of flashing
                // a stretched full-rectangle thumbnail; the bounded refresh schedule retries.
                entry.force_update = true;
                all_ok = false;
                continue;
            }
            if let Some(sz) = src_size {
                if !thumbnail_source_size_plausible(hwnd_from_isize(slot.src_hwnd), sz) {
                    // A minimized/restoring window can report its taskbar-sized or mid-animation
                    // surface. Binding that as `rcSource` produces a tiny cropped thumbnail.
                    // Leave any already-applied geometry alone and retry on the next sync pass.
                    entry.force_update = true;
                    entry.geometry = None;
                    all_ok = false;
                    continue;
                }
            }
            let (rc_src, use_src, fitted) = if let Some(sz) = src_size {
                let explicit_crop = slot.src_crop.and_then(|crop| {
                    if sz.cx <= 20 || sz.cy <= 20 {
                        return None;
                    }
                    let r = RECT {
                        left: (sz.cx as f32 * crop.0.clamp(0.0, 0.9)).round() as i32,
                        top: (sz.cy as f32 * crop.1.clamp(0.0, 0.9)).round() as i32,
                        right: (sz.cx as f32 * crop.2.clamp(0.1, 1.0)).round() as i32,
                        bottom: (sz.cy as f32 * crop.3.clamp(0.1, 1.0)).round() as i32,
                    };
                    (r.right > r.left && r.bottom > r.top).then_some(r)
                });
                let base = if let Some(r) = explicit_crop {
                    Some(r)
                } else if sz.cx > 0 && sz.cy > 0 {
                    let geometry = entry.geometry.as_mut().expect("source geometry cached");
                    if geometry.visible_frame.is_none() {
                        geometry.visible_frame = Some(visible_frame_source_rect(
                            hwnd_from_isize(slot.src_hwnd),
                            sz,
                        ));
                    }
                    geometry.visible_frame.flatten()
                } else {
                    None
                };
                if let Some(base_rect) = base {
                    if slot.cover {
                        // Fill the complete card viewport with a centered crop of the source.
                        // No letterbox bands, no tiny centered window, no aspect distortion.
                        (cover_source_rect(base_rect, slot.dst_rect), true, slot.dst_rect)
                    } else {
                        let sw = (base_rect.right - base_rect.left).max(1) as f32;
                        let sh = (base_rect.bottom - base_rect.top).max(1) as f32;
                        (base_rect, true, fit_dims(sw, sh, slot.dst_rect))
                    }
                } else if slot.cover && slot.src_crop.is_none() && sz.cx > 0 && sz.cy > 0 {
                    let full = RECT {
                        left: 0,
                        top: 0,
                        right: sz.cx,
                        bottom: sz.cy,
                    };
                    (cover_source_rect(full, slot.dst_rect), true, slot.dst_rect)
                } else {
                    (
                        RECT::default(),
                        false,
                        fit_dims(sz.cx as f32, sz.cy as f32, slot.dst_rect),
                    )
                }
            } else {
                (RECT::default(), false, slot.dst_rect)
            };

            let dst_key = (fitted.left, fitted.top, fitted.right, fitted.bottom);
            let src_key = if use_src {
                Some((rc_src.left, rc_src.top, rc_src.right, rc_src.bottom))
            } else {
                None
            };
            // Skip redundant cross-process DWM IPC when thumbnail geometry is unchanged!
            if !entry.force_update && entry.last_dst == Some(dst_key) && entry.last_src == src_key {
                continue;
            }

            let mut flags = DWM_TNP_RECTDESTINATION
                | DWM_TNP_VISIBLE
                | DWM_TNP_OPACITY
                | DWM_TNP_SOURCECLIENTAREAONLY;
            if use_src {
                flags |= DWM_TNP_RECTSOURCE;
            }

            let props = DWM_THUMBNAIL_PROPERTIES {
                dwFlags: flags,
                rcDestination: RECT {
                    left: fitted.left,
                    top: fitted.top,
                    right: fitted.right,
                    bottom: fitted.bottom,
                },
                rcSource: rc_src,
                opacity: 255,
                fVisible: true.into(),
                fSourceClientAreaOnly: false.into(),
            };
            let ok = unsafe { DwmUpdateThumbnailProperties(th, &props).is_ok() };
            if ok {
                entry.last_dst = Some(dst_key);
                entry.last_src = src_key;
                entry.force_update = false;
            } else {
                // Evict stale thumbnail handle if source window died!
                all_ok = false;
                if let Some(dead) = self.thumbs.remove(&slot.src_hwnd) {
                    unsafe {
                        let _ = DwmUnregisterThumbnail(dead.handle);
                    }
                }
            }
        }
        // Register/update incoming thumbnails BEFORE retiring outgoing ones. The previous
        // order left a brief hole where neither the old nor the new underlay was registered;
        // Strip page switches depended on the old underlay staying visible until commit.
        self.thumbs.retain(|src, entry| {
            if !live.contains(src) {
                unsafe {
                    let _ = DwmUnregisterThumbnail(entry.handle);
                }
                false
            } else {
                true
            }
        });
        if all_ok {
            self.last_sync = Some((dest_hwnd, slots.to_vec(), Instant::now()));
        } else {
            self.last_sync = None;
        }
        all_ok
    }
}

impl Drop for DwmThumbManager {
    fn drop(&mut self) {
        self.clear();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn slot(src: isize) -> ThumbSlot {
        ThumbSlot {
            src_hwnd: src,
            dst_rect: ScreenRect { left: 0, top: 0, right: 100, bottom: 80 },
            src_crop: None,
            cover: false,
        }
    }

    #[test]
    fn identical_slot_batches_are_deduplicated_only_within_the_window() {
        let base = Instant::now();
        let slots = [slot(1), slot(2)];
        let last = Some((77isize, slots.to_vec(), base));
        assert!(sync_is_fresh(last.as_ref(), 77, &slots, base + Duration::from_millis(100)));
        assert!(sync_is_fresh(last.as_ref(), 77, &slots, base + SYNC_DEDUP_WINDOW - Duration::from_millis(1)));
        assert!(!sync_is_fresh(last.as_ref(), 77, &slots, base + SYNC_DEDUP_WINDOW));
        // A new destination, changed geometry or a crop flip must bypass the cache.
        assert!(!sync_is_fresh(last.as_ref(), 78, &slots, base));
        let mut moved = slots.clone();
        moved[0].dst_rect.left = 1;
        assert!(!sync_is_fresh(last.as_ref(), 77, &moved, base));
        let mut cropped = slots.clone();
        cropped[1].src_crop = Some((0.1, 0.1, 0.9, 0.9));
        assert!(!sync_is_fresh(last.as_ref(), 77, &cropped, base));
        assert!(!sync_is_fresh(None, 77, &slots, base));
        // A temporal hole larger than the window forces a refresh (self-heal source geometry).
        assert!(!sync_is_fresh(last.as_ref(), 77, &slots, base + Duration::from_secs(2)));
    }

    #[test]
    fn source_geometry_cache_expires_and_requires_an_entry() {
        let now = Instant::now();
        let fresh = SourceGeometry {
            source_size: None,
            visible_frame: None,
            at: now,
        };
        assert!(source_geometry_fresh(Some(&fresh), now, SOURCE_GEOMETRY_TTL));
        let stale = SourceGeometry {
            at: now - SOURCE_GEOMETRY_TTL,
            ..fresh
        };
        assert!(!source_geometry_fresh(Some(&stale), now, SOURCE_GEOMETRY_TTL));
        assert!(!source_geometry_fresh(None, now, SOURCE_GEOMETRY_TTL));
    }

    #[test]
    fn invalidating_geometry_forces_reapply_without_dropping_live_state() {
        let mut manager = DwmThumbManager::default();
        manager.thumbs.insert(
            11,
            CachedThumb {
                handle: 99,
                last_dst: Some((0, 0, 100, 80)),
                last_src: None,
                force_update: false,
                geometry: Some(SourceGeometry {
                    source_size: None,
                    visible_frame: None,
                    at: Instant::now(),
                }),
            },
        );
        manager.last_sync = Some((1, vec![slot(11)], Instant::now()));
        assert!(manager.is_live(11));

        manager.invalidate_geometry();

        let entry = manager.thumbs.get(&11).expect("thumbnail entry kept");
        assert!(entry.force_update);
        assert!(entry.geometry.is_none());
        assert_eq!(entry.last_dst, Some((0, 0, 100, 80)));
        assert!(manager.is_live(11));
        assert!(manager.last_sync.is_none());
    }

    #[test]
    fn invalidating_one_source_only_resets_that_thumbnail() {
        let mut manager = DwmThumbManager::default();
        for id in [11isize, 22] {
            manager.thumbs.insert(
                id,
                CachedThumb {
                    handle: id * 10,
                    last_dst: Some((0, 0, 100, 80)),
                    last_src: Some((0, 0, 300, 200)),
                        force_update: false,
                    geometry: Some(SourceGeometry {
                        source_size: Some(SIZE { cx: 300, cy: 200 }),
                        visible_frame: Some(None),
                        at: Instant::now(),
                    }),
                },
            );
        }
        manager.last_sync = Some((1, vec![slot(11), slot(22)], Instant::now()));

        manager.invalidate_source(11);

        let released = manager.thumbs.get(&11).unwrap();
        assert!(released.force_update);
        assert!(released.geometry.is_none());
        assert_eq!(released.last_dst, Some((0, 0, 100, 80)));
        assert!(manager.is_live(11));
        let other = manager.thumbs.get(&22).unwrap();
        assert!(!other.force_update);
        assert!(other.geometry.is_some());
        assert!(manager.last_sync.is_none());
    }

    #[test]
    fn cover_crop_fills_card_aspect_by_trimming_only_the_excess_axis() {
        let dst = ScreenRect {
            left: 0,
            top: 0,
            right: 573,
            bottom: 333,
        };
        let target = dst.width() as f32 / dst.height() as f32;

        // Landscape 1.8 source into a 1.72 card: trim a little width, keep full height.
        let wide = RECT {
            left: 9,
            top: 0,
            right: 1791,
            bottom: 990,
        };
        let covered = cover_source_rect(wide, dst);
        assert_eq!(covered.top, wide.top);
        assert_eq!(covered.bottom, wide.bottom);
        assert!(covered.left > wide.left && covered.right < wide.right);
        assert!(((covered.right - covered.left) as f32 / (covered.bottom - covered.top) as f32 - target).abs() < 0.01);

        // Portrait-ish 1.2 source into the same card: trim only height, keep full width.
        let narrow = RECT {
            left: 0,
            top: 0,
            right: 1200,
            bottom: 1000,
        };
        let covered = cover_source_rect(narrow, dst);
        assert_eq!(covered.left, narrow.left);
        assert_eq!(covered.right, narrow.right);
        assert!(covered.top > narrow.top && covered.bottom < narrow.bottom);
        assert!(((covered.right - covered.left) as f32 / (covered.bottom - covered.top) as f32 - target).abs() < 0.01);
        assert_eq!(covered.left, narrow.left);
        assert_eq!(covered.right, narrow.right);
    }

    #[test]
    #[ignore = "requires isolated desktop"]
    fn invalidate_re_measures_resized_source_geometry() -> anyhow::Result<()> {
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SetWindowPos, ShowWindow, SWP_NOACTIVATE,
            SWP_NOZORDER, SW_SHOWNOACTIVATE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
        };

        unsafe {
            let src = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("geometry source"),
                WS_POPUP,
                40,
                40,
                320,
                200,
                None,
                None,
                None,
                None,
            )?;
            let dst = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("geometry destination"),
                WS_POPUP,
                420,
                40,
                600,
                400,
                None,
                None,
                None,
                None,
            )?;
            let _ = ShowWindow(src, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(dst, SW_SHOWNOACTIVATE);
            let src_id = src.0 as isize;
            let dst_id = dst.0 as isize;
            let slot = ThumbSlot {
                src_hwnd: src_id,
                dst_rect: ScreenRect {
                    left: 10,
                    top: 10,
                    right: 310,
                    bottom: 210,
                },
                src_crop: None,
                cover: false,
            };
            let mut manager = DwmThumbManager::default();
            manager.sync_slots_ex(dst_id, std::slice::from_ref(&slot));
            let first_size = manager
                .thumbs
                .get(&src_id)
                .and_then(|entry| entry.geometry.as_ref())
                .and_then(|geometry| geometry.source_size)
                .ok_or_else(|| anyhow::anyhow!("initial DWM source size missing"))?;

            let _ = SetWindowPos(
                src,
                None,
                40,
                40,
                700,
                240,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            std::thread::sleep(Duration::from_millis(120));
            manager.invalidate_geometry();
            manager.sync_slots_ex(dst_id, std::slice::from_ref(&slot));

            let entry = manager
                .thumbs
                .get(&src_id)
                .ok_or_else(|| anyhow::anyhow!("thumbnail entry disappeared"))?;
            let second_size = entry
                .geometry
                .as_ref()
                .and_then(|geometry| geometry.source_size)
                .ok_or_else(|| anyhow::anyhow!("refreshed DWM source size missing"))?;
            assert_ne!(
                (first_size.cx, first_size.cy),
                (second_size.cx, second_size.cy),
                "invalidate_geometry must re-query the resized source"
            );
            assert!(
                second_size.cx > first_size.cx,
                "source width should reflect the 320->700 resize: {first_size:?} -> {second_size:?}"
            );
            assert!(manager.is_live(src_id));
            assert!(!entry.force_update, "successful refresh clears the force flag");
            let dst_key = entry.last_dst.ok_or_else(|| anyhow::anyhow!("no destination rect"))?;
            assert!(
                dst_key.0 >= 10 && dst_key.2 <= 310 && dst_key.1 >= 10 && dst_key.3 <= 210,
                "destination stays inside the card viewport: {dst_key:?}"
            );
            assert!(
                (dst_key.2 - dst_key.0) <= 300 && (dst_key.3 - dst_key.1) < 200,
                "wider source aspect should letterbox vertically inside the card: {dst_key:?}"
            );

            let _ = DestroyWindow(src);
            let _ = DestroyWindow(dst);
            Ok(())
        }
    }

    #[test]
    #[ignore = "requires isolated desktop"]
    fn released_hero_thumbnail_rebinds_to_the_restored_source_size() -> anyhow::Result<()> {
        use windows::core::w;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SetWindowPos, ShowWindow, SWP_NOACTIVATE,
            SWP_NOZORDER, SW_SHOWNOACTIVATE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
        };

        unsafe {
            let src = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("restored source fixture"),
                WS_POPUP,
                40,
                40,
                320,
                200,
                None,
                None,
                None,
                None,
            )?;
            let dst = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("sidebar card fixture"),
                WS_POPUP,
                420,
                40,
                600,
                400,
                None,
                None,
                None,
                None,
            )?;
            let _ = ShowWindow(src, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(dst, SW_SHOWNOACTIVATE);
            std::thread::sleep(Duration::from_millis(80));
            let src_id = src.0 as isize;
            let dst_id = dst.0 as isize;
            let dst_rect = ScreenRect {
                left: 10,
                top: 10,
                right: 210,
                bottom: 130,
            };
            let slot = ThumbSlot {
                src_hwnd: src_id,
                dst_rect,
                src_crop: None,
                cover: true,
            };
            let mut manager = DwmThumbManager::default();
            assert!(manager.sync_slots_ex(dst_id, std::slice::from_ref(&slot)));
            let original_size = manager
                .thumbs
                .get(&src_id)
                .and_then(|entry| entry.geometry.as_ref())
                .and_then(|geometry| geometry.source_size)
                .ok_or_else(|| anyhow::anyhow!("initial source size missing"))?;

            // Simulate the source being mounted as a large hero and registered in a small card.
            let _ = SetWindowPos(
                src,
                None,
                40,
                40,
                700,
                500,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            std::thread::sleep(Duration::from_millis(140));
            manager.invalidate_geometry();
            manager.sync_slots_ex(dst_id, std::slice::from_ref(&slot));
            let hero_size = manager
                .thumbs
                .get(&src_id)
                .and_then(|entry| entry.geometry.as_ref())
                .and_then(|geometry| geometry.source_size)
                .ok_or_else(|| anyhow::anyhow!("hero source size missing"))?;
            assert!(hero_size.cx > original_size.cx);
            let hero_src = manager.thumbs.get(&src_id).and_then(|entry| entry.last_src);
            assert!(
                hero_src
                    .is_some_and(|(_, _, right, _)| right > original_size.cx),
                "the stale hero rcSource should span beyond the restored source"
            );

            // Deferred release restores the desktop geometry. Invalidate only this source and
            // reapply immediately, then use the same short 16/32/64 ms retry budget as Stage.
            let _ = SetWindowPos(
                src,
                None,
                40,
                40,
                320,
                200,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
            manager.invalidate_source(src_id);
            manager.sync_slots_ex(dst_id, std::slice::from_ref(&slot));
            let read_size = |manager: &DwmThumbManager| {
                manager
                    .thumbs
                    .get(&src_id)
                    .and_then(|entry| entry.geometry.as_ref())
                    .and_then(|geometry| geometry.source_size)
            };
            for delay in [16u64, 32, 64] {
                if read_size(&manager) == Some(original_size) {
                    break;
                }
                std::thread::sleep(Duration::from_millis(delay));
                manager.invalidate_source(src_id);
                manager.sync_slots_ex(dst_id, std::slice::from_ref(&slot));
            }
            assert_eq!(
                read_size(&manager),
                Some(original_size),
                "released card thumbnail must return to the restored desktop source size"
            );
            let entry = manager.thumbs.get(&src_id).unwrap();
            let (left, top, right, bottom) =
                entry.last_src.ok_or_else(|| anyhow::anyhow!("rcSource missing"))?;
            assert!(
                left >= 0
                    && top >= 0
                    && right <= original_size.cx
                    && bottom <= original_size.cy,
                "rcSource must stay inside the restored source: {left},{top}-{right},{bottom} vs {original_size:?}"
            );
            assert_eq!(
                entry.last_dst,
                Some((dst_rect.left, dst_rect.top, dst_rect.right, dst_rect.bottom)),
                "cover mode must fill the complete sidebar card again"
            );
            let _ = DestroyWindow(src);
            let _ = DestroyWindow(dst);
        }
        Ok(())
    }

    #[test]
    #[ignore = "requires isolated desktop"]
    fn single_post_restore_sync_binds_restored_rcsource_without_retries() -> anyhow::Result<()> {
        use windows::core::w;
        use windows::Win32::UI::HiDpi::{
            SetThreadDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, SetWindowPos, ShowWindow, SWP_NOACTIVATE,
            SWP_NOZORDER, SW_SHOWNOACTIVATE, WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_POPUP,
        };

        unsafe {
            let _ = SetThreadDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
            let src = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("single-pass restore source"),
                WS_POPUP,
                40,
                40,
                320,
                200,
                None,
                None,
                None,
                None,
            )?;
            let dst = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                w!("STATIC"),
                w!("single-pass restore destination"),
                WS_POPUP,
                420,
                40,
                600,
                400,
                None,
                None,
                None,
                None,
            )?;
            let _ = ShowWindow(src, SW_SHOWNOACTIVATE);
            let _ = ShowWindow(dst, SW_SHOWNOACTIVATE);
            std::thread::sleep(Duration::from_millis(80));
            let src_id = src.0 as isize;
            let dst_id = dst.0 as isize;
            let slot = ThumbSlot {
                src_hwnd: src_id,
                dst_rect: ScreenRect { left: 10, top: 10, right: 583, bottom: 217 },
                src_crop: None,
                cover: true,
            };
            let mut manager = DwmThumbManager::default();

            // Simulate source having been hero-sized (previous sidebar thumbnail was unregistered
            // while hero; returning sidebar registers a fresh thumbnail AFTER physical restore).
            let _ = SetWindowPos(src, None, 40, 40, 700, 500, SWP_NOZORDER | SWP_NOACTIVATE);
            std::thread::sleep(Duration::from_millis(120));
            let hero_thumb = manager.thumbs.get(&src_id).map(|e| e.handle);
            assert!(hero_thumb.is_none());
            // Restore to desktop size first, then ONE sync pass without retries:
            let _ = SetWindowPos(src, None, 40, 40, 320, 200, SWP_NOZORDER | SWP_NOACTIVATE);
            assert!(manager.sync_slots_ex(dst_id, std::slice::from_ref(&slot)), "first post-restore sync must apply");
            let entry = manager.thumbs.get(&src_id).expect("thumbnail registered on first pass");
            let sz = entry.geometry.as_ref().and_then(|g| g.source_size).expect("source size");
            assert!(sz.cx < 400, "post-restore sync must measure the restored 320-wide source, got {sz:?}");
            let (l, t, r, b) = entry.last_src.expect("rcSource");
            assert!(l >= 0 && t >= 0 && r <= sz.cx && b <= sz.cy, "rcSource ({l},{t},{r},{b}) must stay inside restored sz ({},{})", sz.cx, sz.cy);
            assert_eq!(entry.last_dst, Some((10, 10, 583, 217)));
            assert!(!entry.force_update);

            let _ = DestroyWindow(src);
            let _ = DestroyWindow(dst);
        }
        Ok(())
    }

}

fn fit_dims(sw: f32, sh: f32, dst: ScreenRect) -> ScreenRect {
    let dw = dst.width().max(1) as f32;
    let dh = dst.height().max(1) as f32;
    let scale = (dw / sw).min(dh / sh);
    let rw = (sw * scale).round() as i32;
    let rh = (sh * scale).round() as i32;
    let ox = dst.left + ((dst.width() - rw) / 2);
    let oy = dst.top + ((dst.height() - rh) / 2);
    ScreenRect {
        left: ox,
        top: oy,
        right: ox + rw,
        bottom: oy + rh,
    }
}

/// Crops `base` (in source pixel coordinates) centrally to the destination aspect so the
/// resulting DWM thumbnail fills the complete destination rectangle edge to edge.
fn cover_source_rect(base: RECT, dst: ScreenRect) -> RECT {
    let base_w = (base.right - base.left).max(1);
    let base_h = (base.bottom - base.top).max(1);
    let target_aspect = dst.width().max(1) as f32 / dst.height().max(1) as f32;
    let base_aspect = base_w as f32 / base_h as f32;
    if base_aspect > target_aspect {
        let crop_w = ((base_h as f32 * target_aspect).round() as i32).clamp(1, base_w);
        let left = base.left + (base_w - crop_w) / 2;
        RECT {
            left,
            top: base.top,
            right: left + crop_w,
            bottom: base.bottom,
        }
    } else {
        let crop_h = ((base_w as f32 / target_aspect).round() as i32).clamp(1, base_h);
        let top = base.top + (base_h - crop_h) / 2;
        RECT {
            left: base.left,
            top,
            right: base.right,
            bottom: top + crop_h,
        }
    }
}

/// Computes the source crop rect in thumbnail pixel coordinates that strips Windows 10/11's
/// invisible ~7px DWM resize/shadow margins so thumbnail edges align symmetrically on all 4 sides.
fn visible_frame_source_rect(src: HWND, sz: SIZE) -> Option<RECT> {
    if sz.cx <= 32 || sz.cy <= 32 {
        return None;
    }
    unsafe {
        if IsIconic(src).as_bool() {
            return None;
        }
        let mut wr = RECT::default();
        if GetWindowRect(src, &mut wr).is_err() {
            return None;
        }
        let mut er = RECT::default();
        if DwmGetWindowAttribute(
            src,
            DWMWA_EXTENDED_FRAME_BOUNDS,
            &mut er as *mut RECT as *mut _,
            std::mem::size_of::<RECT>() as u32,
        )
        .is_err()
        {
            return None;
        }
        let ww = wr.right - wr.left;
        let wh = wr.bottom - wr.top;
        if ww <= 0 || wh <= 0 {
            return None;
        }
        let ew = er.right - er.left;
        let eh = er.bottom - er.top;
        // During a minimize/restore animation DWM can report a transient extended frame that
        // is much smaller or offset from the real window rect. Cropping against that yields a
        // tiny slice of the window; fall back to the full source instead.
        if ew <= 0
            || eh <= 0
            || ew * 100 < ww * 50
            || eh * 100 < wh * 50
            || ew * 100 > ww * 180
            || eh * 100 > wh * 180
        {
            return None;
        }
        let il = ((er.left - wr.left).max(0) as f32 * (sz.cx as f32 / ww as f32)).round() as i32;
        let it = ((er.top - wr.top).max(0) as f32 * (sz.cy as f32 / wh as f32)).round() as i32;
        let ir = ((wr.right - er.right).max(0) as f32 * (sz.cx as f32 / ww as f32)).round() as i32;
        let ib =
            ((wr.bottom - er.bottom).max(0) as f32 * (sz.cy as f32 / wh as f32)).round() as i32;
        if il > sz.cx / 4 || ir > sz.cx / 4 || it > sz.cy / 4 || ib > sz.cy / 4 {
            return None;
        }
        if il == 0 && it == 0 && ir == 0 && ib == 0 {
            return None;
        }
        let left = il.clamp(0, sz.cx - 16);
        let top = it.clamp(0, sz.cy - 16);
        let right = (sz.cx - ir).clamp(left + 16, sz.cx);
        let bottom = (sz.cy - ib).clamp(top + 16, sz.cy);
        Some(RECT {
            left,
            top,
            right,
            bottom,
        })
    }
}
