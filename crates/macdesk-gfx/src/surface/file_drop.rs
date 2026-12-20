use super::{ANY_WIN_EVENT, WindowEvent};
use parking_lot::Mutex;
use std::{
    cell::Cell,
    collections::VecDeque,
    sync::{Arc, atomic::Ordering},
};
use windows::Win32::{
    Foundation::{HWND, POINT, POINTL},
    Graphics::Gdi::ScreenToClient,
    System::{
        Com::{DVASPECT_CONTENT, FORMATETC, IDataObject, TYMED_HGLOBAL},
        Ole::{
            CF_HDROP, DROPEFFECT, DROPEFFECT_COPY, DROPEFFECT_LINK, DROPEFFECT_NONE, IDropTarget,
            IDropTarget_Impl, OleInitialize, OleUninitialize, RegisterDragDrop, ReleaseStgMedium,
            RevokeDragDrop,
        },
        SystemServices::MODIFIERKEYS_FLAGS,
    },
    UI::{
        HiDpi::GetDpiForWindow,
        Shell::{DragQueryFileW, HDROP},
    },
};
use windows::core::{Ref, Result, implement};

type Queue = Arc<Mutex<VecDeque<WindowEvent>>>;

pub(super) fn paths(hdrop: HDROP) -> Vec<String> {
    let mut files = Vec::new();
    unsafe {
        for i in 0..DragQueryFileW(hdrop, u32::MAX, None) {
            let len = DragQueryFileW(hdrop, i, None);
            if len == 0 {
                continue;
            }
            let mut buf = vec![0; len as usize + 1];
            if DragQueryFileW(hdrop, i, Some(&mut buf)) == len {
                if let Ok(file) = String::from_utf16(&buf[..len as usize]) {
                    files.push(file);
                }
            }
        }
    }
    files
}

pub(super) fn register(hwnd: HWND, queue: Queue) -> bool {
    unsafe {
        if OleInitialize(None).is_err() {
            return false;
        }
        let target: IDropTarget = FileTarget {
            hwnd: hwnd.0 as isize,
            queue,
            accepted: Cell::new(false),
        }
        .into();
        if RegisterDragDrop(hwnd, &target).is_err() {
            drop(target);
            OleUninitialize();
            return false;
        }
        true
    }
}

pub(super) fn unregister(hwnd: HWND) {
    unsafe {
        let _ = RevokeDragDrop(hwnd);
        OleUninitialize();
    }
}

#[implement(IDropTarget)]
struct FileTarget {
    hwnd: isize,
    queue: Queue,
    accepted: Cell<bool>,
}

fn format() -> FORMATETC {
    FORMATETC {
        cfFormat: CF_HDROP.0,
        dwAspect: DVASPECT_CONTENT.0,
        lindex: -1,
        tymed: TYMED_HGLOBAL.0 as u32,
        ..Default::default()
    }
}

impl FileTarget_Impl {
    fn push(&self, event: WindowEvent) -> bool {
        let mut q = self.queue.lock();
        if matches!(q.back(), Some(WindowEvent::FileDrag(_))) {
            q.pop_back();
        }
        if q.len() >= 256 {
            return false;
        }
        q.push_back(event);
        ANY_WIN_EVENT.store(true, Ordering::Release);
        true
    }

    fn point(&self, pt: &POINTL) -> Option<(f32, f32)> {
        let hwnd = HWND(self.hwnd as _);
        let mut p = POINT { x: pt.x, y: pt.y };
        unsafe {
            if !ScreenToClient(hwnd, &mut p).as_bool() {
                return None;
            }
            let dpi = GetDpiForWindow(hwnd);
            let scale = dpi.max(96) as f32 / 96.0;
            Some((p.x as f32 / scale, p.y as f32 / scale))
        }
    }

    fn feedback(&self, pt: &POINTL, effect: *mut DROPEFFECT) {
        let point = self.accepted.get().then(|| self.point(pt)).flatten();
        let allowed = unsafe { *effect };
        let result = if point.is_some() {
            safe_effect(allowed)
        } else {
            DROPEFFECT_NONE
        };
        unsafe {
            *effect = result;
        }
        self.push(WindowEvent::FileDrag(if result == DROPEFFECT_NONE {
            None
        } else {
            point
        }));
    }
}

// File moves run in the app after the event is dequeued. Never tell a drag source
// to delete its originals (MOVE), even on partial failure or when only pinning.
fn safe_effect(allowed: DROPEFFECT) -> DROPEFFECT {
    if allowed.0 & DROPEFFECT_COPY.0 != 0 {
        DROPEFFECT_COPY
    } else if allowed.0 & DROPEFFECT_LINK.0 != 0 {
        DROPEFFECT_LINK
    } else {
        DROPEFFECT_NONE
    }
}

impl IDropTarget_Impl for FileTarget_Impl {
    fn DragEnter(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        self.accepted.set(
            data.as_ref()
                .is_some_and(|d| unsafe { d.QueryGetData(&format()).is_ok() }),
        );
        self.feedback(pt, effect);
        Ok(())
    }

    fn DragOver(&self, _: MODIFIERKEYS_FLAGS, pt: &POINTL, effect: *mut DROPEFFECT) -> Result<()> {
        self.feedback(pt, effect);
        Ok(())
    }

    fn DragLeave(&self) -> Result<()> {
        self.accepted.set(false);
        self.push(WindowEvent::FileDrag(None));
        Ok(())
    }

    fn Drop(
        &self,
        data: Ref<IDataObject>,
        _: MODIFIERKEYS_FLAGS,
        pt: &POINTL,
        effect: *mut DROPEFFECT,
    ) -> Result<()> {
        let allowed = safe_effect(unsafe { *effect });
        unsafe {
            *effect = DROPEFFECT_NONE;
        }
        let accepted = self.accepted.replace(false);
        self.push(WindowEvent::FileDrag(None));
        if !accepted || allowed == DROPEFFECT_NONE {
            return Ok(());
        }
        let (Some(d), Some(point)) = (data.as_ref(), self.point(pt)) else {
            return Ok(());
        };
        unsafe {
            let mut medium = d.GetData(&format())?;
            let files = if medium.tymed == TYMED_HGLOBAL.0 as u32 {
                paths(HDROP(medium.u.hGlobal.0))
            } else {
                vec![]
            };
            ReleaseStgMedium(&mut medium);
            if !files.is_empty()
                && self.push(WindowEvent::DroppedFiles {
                    paths: files,
                    point: Some(point),
                })
            {
                *effect = allowed;
            }
        }
        Ok(())
    }
}
