use crate::util::hwnd_from_isize;
use macdesk_core::dock_metrics::ScreenRect;
use std::collections::HashMap;
use windows::Win32::Foundation::{HWND, RECT, SIZE};
use windows::Win32::Graphics::Dwm::{
    DwmGetWindowAttribute, DwmQueryThumbnailSourceSize, DwmRegisterThumbnail,
    DwmUnregisterThumbnail, DwmUpdateThumbnailProperties, DWMWA_EXTENDED_FRAME_BOUNDS,
    DWM_THUMBNAIL_PROPERTIES, DWM_TNP_OPACITY, DWM_TNP_RECTDESTINATION, DWM_TNP_RECTSOURCE,
    DWM_TNP_SOURCECLIENTAREAONLY, DWM_TNP_VISIBLE,
};
use windows::Win32::UI::WindowsAndMessaging::{GetWindowRect, IsIconic};

#[derive(Debug, Clone, Copy)]
pub struct ThumbSlot {
    pub src_hwnd: isize,
    pub dst_rect: ScreenRect,
    /// Optional normalized source crop `(x0, y0, x1, y1)` in `[0.0, 1.0]` for Cockpit `自定景框`!
    pub src_crop: Option<(f32, f32, f32, f32)>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct CachedThumb {
    handle: isize,
    last_dst: Option<(i32, i32, i32, i32)>,
    last_src: Option<(i32, i32, i32, i32)>,
}

/// Hardware-composited DWM live window thumbnail manager for Dock hover previews & Stage Wall Cockpit.
#[derive(Default)]
pub struct DwmThumbManager {
    thumbs: HashMap<isize, CachedThumb>, // src_hwnd -> CachedThumb
}

impl DwmThumbManager {
    pub fn is_live(&self, hwnd: isize) -> bool {
        self.thumbs.get(&hwnd).is_some_and(|entry| entry.last_dst.is_some())
    }

    pub fn clear(&mut self) {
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
        let dest = hwnd_from_isize(dest_hwnd);
        let live: std::collections::HashSet<isize> = slots.iter().map(|s| s.src_hwnd).collect();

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
                        }),
                        Err(_) => continue,
                    }
                },
            };
            let th = entry.handle;

            let src_size = unsafe { DwmQueryThumbnailSourceSize(th).ok() };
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
                    if let Some(vis_rc) = visible_frame_source_rect(hwnd_from_isize(slot.src_hwnd), sz) {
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
                if let Some(dead) = self.thumbs.remove(&slot.src_hwnd) {
                    unsafe {
                        let _ = DwmUnregisterThumbnail(dead.handle);
                    }
                }
            }
        }
    }
}

impl Drop for DwmThumbManager {
    fn drop(&mut self) {
        self.clear();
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
