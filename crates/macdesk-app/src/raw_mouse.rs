//! The primary Stage Wall replaces the shell. Secondary walls only consume local
//! window events and must never disable the shared hover/click input for other screens.
use crate::StageWallView;
use macdesk_core::state::AppSnapshot;
use macdesk_gfx::surface::{
    is_raw_mouse_sink_active, register_raw_mouse_sink, unregister_raw_mouse_sink,
};
use windows::Win32::Foundation::HWND;

pub(super) fn wanted(locked: bool, snap: &AppSnapshot, primary_open: bool) -> bool {
    !locked && !snap.shell_suspended() && !primary_open
}

/// Use the primary wall directly so callers cannot accidentally pass stage_any_open().
pub(super) fn reconcile(hwnd: HWND, locked: bool, snap: &AppSnapshot, primary: &StageWallView) {
    let enable = wanted(locked, snap, primary.open);
    if enable != is_raw_mouse_sink_active() {
        if enable {
            register_raw_mouse_sink(hwnd);
        } else {
            unregister_raw_mouse_sink();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_resume_when_all_shell_blockers_clear() {
        for bits in 0..16 {
            let snap = AppSnapshot {
                fullscreen_active: bits & 1 != 0,
                native_compatibility: bits & 2 != 0,
                ..Default::default()
            };
            assert_eq!(wanted(bits & 4 != 0, &snap, bits & 8 != 0), bits == 0);
        }
    }

    #[test]
    #[ignore = "process-wide Raw Input registration; run alone on an isolated desktop"]
    fn fullscreen_exit_restores_mouse_with_secondary_stage() {
        use windows::Win32::UI::Input::{
            GetRegisteredRawInputDevices, RAWINPUTDEVICE, RIDEV_INPUTSINK,
        };
        use windows::Win32::UI::WindowsAndMessaging::{
            GWL_EXSTYLE, GetWindowLongPtrW, WS_EX_TRANSPARENT,
        };

        fn mouse_target() -> Option<HWND> {
            let mut devices = [RAWINPUTDEVICE::default(); 16];
            let mut count = devices.len() as u32;
            let n = unsafe {
                GetRegisteredRawInputDevices(
                    Some(devices.as_mut_ptr()),
                    &mut count,
                    size_of::<RAWINPUTDEVICE>() as u32,
                )
            };
            assert_ne!(n, u32::MAX);
            devices[..n as usize]
                .iter()
                .find(|d| d.usUsagePage == 1 && d.usUsage == 2 && d.dwFlags == RIDEV_INPUTSINK)
                .map(|d| d.hwndTarget)
        }

        fn transparent(hwnd: HWND) -> bool {
            unsafe { GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TRANSPARENT.0 != 0 }
        }

        let mut cfg = crate::MacDeskConfig::default();
        cfg.menubar.hide_mode = "dodge".into();
        cfg.dock.hide_mode = "always".into();
        cfg.dock.secondary_enabled = true;
        let side_config = cfg.dock.for_secondary();
        let mut bar = crate::MenuBarView::new(1280, 720).unwrap();
        let hwnd = bar.win.hwnd();
        let mut primary = StageWallView::new(1280, 720).unwrap();
        let monitor = crate::ScreenRect {
            left: -900,
            top: 0,
            right: 0,
            bottom: 720,
        };
        let mut secondary = StageWallView::new_for_monitor(monitor).unwrap();
        let mut dock = crate::DockView::new(1280, 720, &cfg).unwrap();
        let mut side = crate::DockView::new_for_monitor(monitor, &side_config, true).unwrap();
        let check = |locked, snap: &AppSnapshot, primary: &StageWallView, expected: bool| {
            reconcile(hwnd, locked, snap, primary);
            assert_eq!(is_raw_mouse_sink_active(), expected);
            assert_eq!(mouse_target(), expected.then_some(hwnd));
        };
        let mut snap = AppSnapshot::default();
        check(false, &snap, &primary, true);
        secondary.open_with_config(&cfg);
        assert!(crate::stage_any_open(
            &primary,
            std::slice::from_ref(&secondary)
        ));
        check(false, &snap, &primary, true);

        let gpu = crate::GpuDevice::new_with_mode(crate::RendererMode::Warp).unwrap();
        let theme = &crate::Theme::LIGHT;
        for _ in 0..8 {
            snap.fullscreen_active = true;
            check(false, &snap, &primary, false);
            bar.sync_hide_target(&cfg, &snap, false);
            dock.sync_hide_target(&cfg, &cfg.dock, &snap);
            side.sync_hide_target(&cfg, &side_config, &snap);
            assert!(
                [hwnd, dock.win.hwnd(), side.win.hwnd()]
                    .into_iter()
                    .all(transparent)
            );
            snap.fullscreen_active = false;
            check(false, &snap, &primary, true);
        }

        // Feed logical coordinates to the real views without moving the user's mouse.
        bar.sync_hide_target(&cfg, &snap, false);
        for _ in 0..60 {
            bar.tick(1.0 / 60.0, &cfg, &snap, false);
        }
        bar.render(&gpu, &cfg, &snap, theme);
        bar.update_global_cursor(38.0, 3.0, &cfg, &snap, false);
        assert!(!transparent(hwnd), "menubar stayed click-through");
        let mut actions = Vec::new();
        for (view, config, x) in [
            (&mut dock, &cfg.dock, 640.0),
            (&mut side, &side_config, -450.0),
        ] {
            let scale = view.win.dpi_scale.max(0.5);
            view.sync_hide_target(&cfg, config, &snap);
            view.render(&gpu, &cfg, config, &snap, theme);
            view.update_global_cursor(x / scale, 719.0 / scale, &cfg, config, &snap);
            std::thread::sleep(std::time::Duration::from_millis(110));
            for _ in 0..60 {
                view.tick(1.0 / 60.0, config, &mut actions);
            }
            view.render(&gpu, &cfg, config, &snap, theme);
            view.update_global_cursor(x / scale, 720.0 / scale - 36.0, &cfg, config, &snap);
            assert!(
                !transparent(view.win.hwnd()),
                "Dock at x={x} stayed click-through"
            );
        }
        secondary.close();
        check(false, &snap, &primary, true);
        primary.open_with_config(&cfg);
        check(false, &snap, &primary, false);
        snap.fullscreen_active = true;
        check(false, &snap, &primary, false);
        snap.fullscreen_active = false;
        check(false, &snap, &primary, false);
        primary.close();
        check(false, &snap, &primary, true);
        snap.native_compatibility = true;
        check(false, &snap, &primary, false);
        check(true, &snap, &primary, false);
        snap.native_compatibility = false;
        check(true, &snap, &primary, false);
        check(false, &snap, &primary, true);
        assert!(unregister_raw_mouse_sink());
        assert_eq!(mouse_target(), None);
    }
}
