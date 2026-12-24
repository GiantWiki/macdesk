//! Synthetic benchmark for `DwmThumbManager::sync_slots_ex`.
//!
//! Creates a batch of invisible (layered, alpha=1) top-level windows and a destination,
//! then calls the real DWM thumbnail sync path repeatedly:
//!   1. identical slots (what every hover-only stage repaint does today)
//!   2. moving destination rects (what animation / drag does)
//! Timings go to stderr; stdout stays deterministic for whole-workload comparisons.
#![windows_subsystem = "console"]

use macdesk_core::dock_metrics::ScreenRect;
use macdesk_win32::dwm_thumb::{DwmThumbManager, ThumbSlot};
use std::time::Instant;
use windows::core::PCWSTR;
use windows::Win32::Foundation::{COLORREF, HWND};
use windows::Win32::UI::WindowsAndMessaging::*;

unsafe fn pump() {
    unsafe {
        let mut msg = MSG::default();
        while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

unsafe fn create(topmost_alpha: u8, title: &str, x: i32, y: i32, w: i32, h: i32) -> HWND {
    let class = windows::core::w!("STATIC");
    let title: Vec<u16> = title.encode_utf16().chain(std::iter::once(0)).collect();
    unsafe {
        let hwnd = CreateWindowExW(
            WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED,
            class,
            PCWSTR(title.as_ptr()),
            WS_POPUP,
            x,
            y,
            w,
            h,
            None,
            None,
            None,
            None,
        )
        .expect("create benchmark window");
        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
        let _ = SetLayeredWindowAttributes(hwnd, COLORREF(0), topmost_alpha, LWA_ALPHA);
        hwnd
    }
}

fn main() -> anyhow::Result<()> {
    let windows: usize = std::env::args().nth(1).and_then(|s| s.parse().ok()).unwrap_or(8);
    let loops: usize = std::env::args().nth(2).and_then(|s| s.parse().ok()).unwrap_or(300);
    unsafe {
        let dest = create(1, "MacDesk thumbnail bench", 40, 40, 900, 600);
        let mut sources = Vec::with_capacity(windows);
        for i in 0..windows {
            let hwnd = create(
                1,
                &format!("MacDesk thumb bench source {i}"),
                -3000 - (i as i32) * 30,
                -3000,
                360 + (i as i32) * 7,
                240,
            );
            sources.push(hwnd.0 as isize);
        }
        pump();
        let mut manager = DwmThumbManager::default();
        let slots: Vec<ThumbSlot> = sources
            .iter()
            .enumerate()
            .map(|(i, &src_hwnd)| ThumbSlot {
                src_hwnd,
                dst_rect: ScreenRect {
                    left: 10 + (i as i32 % 4) * 220,
                    top: 10 + (i as i32 / 4) * 150,
                    right: 210 + (i as i32 % 4) * 220,
                    bottom: 130 + (i as i32 / 4) * 150,
                },
                src_crop: None,
                cover: false,
            })
            .collect();
        manager.sync_slots_ex(dest.0 as isize, &slots);
        pump();
        let live = slots.iter().filter(|s| manager.is_live(s.src_hwnd)).count();

        let t0 = Instant::now();
        for _ in 0..loops {
            manager.sync_slots_ex(dest.0 as isize, &slots);
        }
        let steady = t0.elapsed();

        let mut moved = slots.clone();
        let t1 = Instant::now();
        for n in 0..loops {
            for (i, s) in moved.iter_mut().enumerate() {
                s.dst_rect.left = 10 + (i as i32 % 4) * 220 + (n as i32 % 21);
                s.dst_rect.right = s.dst_rect.left + 200;
            }
            manager.sync_slots_ex(dest.0 as isize, &moved);
        }
        let moving = t1.elapsed();

        eprintln!(
            "THUMB_BENCH windows={windows} loops={loops} live={live} steady_ms={:.1} steady_us_per_call={:.1} moving_ms={:.1} moving_us_per_call={:.1}",
            steady.as_secs_f64() * 1000.0,
            steady.as_secs_f64() * 1e6 / loops as f64,
            moving.as_secs_f64() * 1000.0,
            moving.as_secs_f64() * 1e6 / loops as f64,
        );
        println!("THUMB_BENCH_OK windows={windows} loops={loops} live={live}");

        manager.clear();
        for &s in &sources {
            let _ = DestroyWindow(HWND(s as *mut _));
        }
        let _ = DestroyWindow(dest);
        pump();
    }
    Ok(())
}
