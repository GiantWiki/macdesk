//! Run on a private desktop only. Exercise real Win32 placement and nonblocking release.
use macdesk_win32::window_preview::StageLivePreview;
use macdesk_win32::windows::window_restore_rect;
use std::time::{Duration, Instant};
use windows::Win32::UI::WindowsAndMessaging::*;

fn pump_preview(ms: u64) {
    use windows::Win32::UI::WindowsAndMessaging::*;
    let end = Instant::now() + Duration::from_millis(ms);
    while Instant::now() < end {
        let mut msg = MSG::default();
        unsafe {
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
        }
        std::thread::sleep(Duration::from_millis(3));
    }
}

#[test]
#[ignore = "requires isolated desktop"]
fn maximized_reflow_and_user_takeover() -> anyhow::Result<()> {
    unsafe {
        let target = CreateWindowExW(
            WS_EX_TOOLWINDOW, windows::core::w!("STATIC"), windows::core::w!("Test source"),
            WS_OVERLAPPEDWINDOW, 80, 80, 500, 360, None, None, None, None,
        )?;
        let id = target.0 as isize;
        let _ = ShowWindow(target, SW_SHOWMAXIMIZED);
        pump_preview(120);
        assert!(IsZoomed(target).as_bool());
        let _ = ShowWindow(target, SW_MINIMIZE);
        pump_preview(120);
        let original = window_restore_rect(id).unwrap();
        let cover = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW, windows::core::w!("STATIC"), windows::core::w!("Test cover"),
            WS_POPUP, 0, 0, GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN),
            None, None, None, None,
        )?;
        let _ = ShowWindow(cover, SW_SHOW);
        let begin = || StageLivePreview::start_auto(cover.0 as isize, id, std::process::id(), Some(1.6)).unwrap();
        let source = begin();
        pump_preview(360);
        assert!(!IsIconic(target).as_bool());
        assert!(!IsZoomed(target).as_bool());
        assert_ne!(window_restore_rect(id), Some(original));
        assert!(StageLivePreview::busy(id));
        drop(source);
        pump_preview(360);
        assert!(!StageLivePreview::busy(id));
        assert!(IsIconic(target).as_bool());
        assert_eq!(window_restore_rect(id), Some(original));
        let _ = ShowWindow(target, SW_RESTORE);
        pump_preview(160);
        assert!(IsZoomed(target).as_bool(), "lost maximized state");
        let _ = ShowWindow(target, SW_MINIMIZE);
        pump_preview(160);
        let source = begin();
        pump_preview(360);
        assert!(!IsIconic(target).as_bool());
        SetWindowPos(target, None, 45, 48, 580, 400, SWP_NOZORDER | SWP_NOACTIVATE)?;
        let user_rect = window_restore_rect(id).unwrap();
        drop(source);
        pump_preview(300);
        assert!(!IsIconic(target).as_bool());
        assert_eq!(window_restore_rect(id), Some(user_rect));
        DestroyWindow(target)?;
        DestroyWindow(cover)?;
    }
    Ok(())
}

#[test]
#[ignore = "requires isolated desktop"]
fn dock_hover_restores_temporarily_without_stealing_user_moves() -> anyhow::Result<()> {
    unsafe {
        let target = CreateWindowExW(
            WS_EX_TOOLWINDOW,
            windows::core::w!("STATIC"),
            windows::core::w!("Dock preview fixture"),
            WS_OVERLAPPEDWINDOW,
            120,
            120,
            520,
            360,
            None,
            None,
            None,
            None,
        )?;
        let id = target.0 as isize;
        let _ = ShowWindow(target, SW_SHOWNOACTIVATE);
        pump_preview(80);
        let original = window_restore_rect(id).unwrap();
        let _ = ShowWindow(target, SW_MINIMIZE);
        pump_preview(120);
        assert!(IsIconic(target).as_bool());

        let lease = StageLivePreview::start_dock_preview(id, std::process::id()).unwrap();
        pump_preview(320);
        assert!(!IsIconic(target).as_bool(), "dock hover should temporarily restore");
        assert_eq!(window_restore_rect(id), Some(original));
        drop(lease);
        pump_preview(300);
        assert!(IsIconic(target).as_bool(), "dropping hover lease re-minimizes");
        assert_eq!(window_restore_rect(id), Some(original));

        let lease = StageLivePreview::start_dock_preview(id, std::process::id()).unwrap();
        pump_preview(280);
        assert!(!IsIconic(target).as_bool());
        SetWindowPos(
            target,
            None,
            180,
            160,
            540,
            380,
            SWP_NOZORDER | SWP_NOACTIVATE,
        )?;
        pump_preview(120);
        drop(lease);
        pump_preview(300);
        assert!(!IsIconic(target).as_bool(), "user move transfers ownership");
        DestroyWindow(target)?;
    }
    Ok(())
}
