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

impl DwmThumbManager {
    pub fn is_live(&self, hwnd: isize) -> bool {
        self.thumbs.get(&hwnd).is_some_and(|entry| entry.last_dst.is_some())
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
            })
            .collect();
        self.sync_slots_ex(dest_hwnd, &wrapped);
    }

    pub fn sync_slots_ex(&mut self, dest_hwnd: isize, slots: &[ThumbSlot]) {
        let now = Instant::now();
        if sync_is_fresh(self.last_sync.as_ref(), dest_hwnd, slots, now) {
            return;
        }
        let dest = hwnd_from_isize(dest_hwnd);
        let live: std::collections::HashSet<isize> = slots.iter().map(|s| s.src_hwnd).collect();
        let mut all_ok = true;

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

        for slot in slots {
            let entry = match self.thumbs.get_mut(&slot.src_hwnd) {
                Some(existing) => existing,
                None => unsafe {
                    match DwmRegisterThumbnail(dest, hwnd_from_isize(slot.src_hwnd)) {
                        Ok(h) => self.thumbs.entry(slot.src_hwnd).or_insert(CachedThumb {
                            handle: h,
                            last_dst: None,
                            last_src: None,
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
            let (rc_src, use_src, fitted) = if let (Some(crop), Some(sz)) = (slot.src_crop, src_size)
            {
                if sz.cx > 20 && sz.cy > 20 {
                    let r = RECT {
                        left: (sz.cx as f32 * crop.0.clamp(0.0, 0.9)).round() as i32,
                        top: (sz.cy as f32 * crop.1.clamp(0.0, 0.9)).round() as i32,
                        right: (sz.cx as f32 * crop.2.clamp(0.1, 1.0)).round() as i32,
                        bottom: (sz.cy as f32 * crop.3.clamp(0.1, 1.0)).round() as i32,
                    };
                    let sw = (r.right - r.left).max(1) as f32;
                    let sh = (r.bottom - r.top).max(1) as f32;
                    (r, true, fit_dims(sw, sh, slot.dst_rect))
                } else {
                    (RECT::default(), false, slot.dst_rect)
                }
            } else if let Some(sz) = src_size {
                if sz.cx > 0 && sz.cy > 0 {
                    let visible = {
                        let geometry = entry.geometry.as_mut().expect("source geometry cached");
                        if geometry.visible_frame.is_none() {
                            geometry.visible_frame = Some(visible_frame_source_rect(
                                hwnd_from_isize(slot.src_hwnd),
                                sz,
                            ));
                        }
                        geometry.visible_frame.flatten()
                    };
                    if let Some(vis_rc) = visible {
                        let sw = (vis_rc.right - vis_rc.left).max(1) as f32;
                        let sh = (vis_rc.bottom - vis_rc.top).max(1) as f32;
                        (vis_rc, true, fit_dims(sw, sh, slot.dst_rect))
                    } else {
                        (
                            RECT::default(),
                            false,
                            fit_dims(sz.cx as f32, sz.cy as f32, slot.dst_rect),
                        )
                    }
                } else {
                    (RECT::default(), false, slot.dst_rect)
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
            if entry.last_dst == Some(dst_key) && entry.last_src == src_key {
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
        if all_ok {
            self.last_sync = Some((dest_hwnd, slots.to_vec(), Instant::now()));
        } else {
            self.last_sync = None;
        }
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
        let il = ((er.left - wr.left).max(0) as f32 * (sz.cx as f32 / ww as f32)).round() as i32;
        let it = ((er.top - wr.top).max(0) as f32 * (sz.cy as f32 / wh as f32)).round() as i32;
        let ir = ((wr.right - er.right).max(0) as f32 * (sz.cx as f32 / ww as f32)).round() as i32;
        let ib =
            ((wr.bottom - er.bottom).max(0) as f32 * (sz.cy as f32 / wh as f32)).round() as i32;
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
