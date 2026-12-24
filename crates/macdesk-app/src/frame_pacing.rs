//! Per-display frame pacing shared by the single UI loop.
//!
//! A MacDesk process owns windows on several displays, each with its own refresh rate and
//! its own configured animation cap. Two distinct rates matter:
//! - the loop's pacing rate: the fastest allowed rate among currently animating displays;
//! - each display's tick cadence: its own refresh rate capped by its own configured value.
//!
//! The loop paces globally, while `MonitorCadence` skips animation ticks on displays that
//! are not due yet. A 30 FPS primary therefore stays at 30 while a 120 FPS secondary runs
//! at 120 in the same process.

use macdesk_core::dock_metrics::ScreenRect;
use std::time::{Duration, Instant};

const INITIAL_SYNC_STEP_FPS: f32 = 120.0;

#[derive(Debug, Clone, PartialEq)]
pub struct MonitorTarget {
    pub device: String,
    pub rect: ScreenRect,
    pub refresh_hz: u32,
}

impl MonitorTarget {
    pub fn from_mode(mode: macdesk_win32::windows::MonitorMode) -> Self {
        Self {
            device: mode.device,
            rect: mode.rect,
            refresh_hz: mode.refresh_hz,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FramePacing {
    /// Let DWM VSync pace the loop. Used when the fastest active display is allowed to run
    /// at the fastest attached refresh rate.
    DisplaySync,
    /// Explicit time limit below the fastest display refresh. A post-commit wait keeps
    /// loop iterations at least `1 / fps` apart without waiting for a global DWM tick.
    TimeLimit(u32),
}

/// Allowed animation cadence for one display: `cap` clamped by its own refresh, or the
/// display refresh itself when following the screen. `None` means refresh is unknown and
/// no explicit cap was configured; such a display ticks with the display-sync loop.
pub fn monitor_target_fps(refresh_hz: u32, cap: Option<u32>) -> Option<u32> {
    match (refresh_hz > 0, cap) {
        (true, Some(cap)) => Some(cap.min(refresh_hz).max(1)),
        (true, None) => Some(refresh_hz),
        (false, Some(cap)) => Some(cap.max(1)),
        (false, None) => None,
    }
}

pub fn fastest_refresh_hz(monitors: &[MonitorTarget]) -> Option<u32> {
    monitors
        .iter()
        .map(|monitor| monitor.refresh_hz)
        .filter(|hz| *hz > 0)
        .max()
}

/// Effective maximum loop FPS when every display is considered active (fallback for
/// untracked renders). Each display's own cap is still applied before taking the max.
pub fn max_allowed_fps(monitors: &[MonitorTarget], caps: &[Option<u32>]) -> Option<u32> {
    monitors
        .iter()
        .enumerate()
        .filter_map(|(index, monitor)| {
            monitor_target_fps(
                monitor.refresh_hz,
                caps.get(index).copied().flatten(),
            )
            .or((monitor.refresh_hz > 0).then_some(monitor.refresh_hz))
        })
        .max()
}

/// Resolve the loop pacing for the currently animating displays.
///
/// `caps` is aligned with `monitors`; `None` means follow that display.
pub fn resolve_frame_pacing(
    monitors: &[MonitorTarget],
    caps: &[Option<u32>],
    active: &[ScreenRect],
    all_active: bool,
) -> FramePacing {
    let Some(fastest_hz) = fastest_refresh_hz(monitors) else {
        return FramePacing::DisplaySync;
    };
    if active.is_empty() && !all_active {
        return FramePacing::DisplaySync;
    }

    let allowed_for = |index: usize| -> u32 {
        let monitor = &monitors[index];
        let cap = caps.get(index).copied().flatten();
        monitor_target_fps(monitor.refresh_hz, cap)
            .or((monitor.refresh_hz > 0).then_some(monitor.refresh_hz))
            .unwrap_or(1)
            .max(1)
    };

    let mut target_fps = 0u32;
    let mut unknown_active = false;
    if !all_active {
        for rect in active {
            match monitors.iter().position(|monitor| monitor.rect == *rect) {
                Some(index) => target_fps = target_fps.max(allowed_for(index)),
                None => unknown_active = true,
            }
        }
    }
    if all_active || unknown_active || target_fps == 0 {
        target_fps = (0..monitors.len())
            .map(allowed_for)
            .max()
            .unwrap_or(1);
    }

    if target_fps >= fastest_hz {
        FramePacing::DisplaySync
    } else {
        FramePacing::TimeLimit(target_fps.max(1))
    }
}

/// Per-display tick scheduler. The loop may run at the fastest active display's rate while
/// this state skips ticks on slower/configured-lower displays until their own next deadline.
#[derive(Debug, Clone, Default)]
pub struct MonitorCadence {
    last_tick: Option<Instant>,
    next_due: Option<Instant>,
    animating: bool,
}

impl MonitorCadence {
    /// Returns the animation `dt` when this display should tick now, or `None` to skip it
    /// this loop iteration. A display that was idle is always allowed to tick immediately
    /// so hover/click animations start without waiting for a previous schedule.
    pub fn begin(&mut self, now: Instant, target_fps: Option<u32>, wake: bool) -> Option<f32> {
        let was_animating = self.animating;
        let due = wake
            || !was_animating
            || self.next_due.is_none_or(|deadline| now >= deadline);
        if !due {
            return None;
        }
        let dt = if wake || !was_animating || self.last_tick.is_none() {
            target_fps.map_or(1.0 / INITIAL_SYNC_STEP_FPS, |fps| {
                1.0 / fps.max(1) as f32
            })
        } else {
            let elapsed = now.duration_since(self.last_tick.unwrap()).as_secs_f32();
            elapsed.clamp(0.001, 0.05)
        };
        self.last_tick = Some(now);
        Some(dt)
    }

    /// Records whether the views on this display still need another animation frame and
    /// schedules the display's next phase-corrected deadline.
    pub fn finish(&mut self, now: Instant, animating: bool, target_fps: Option<u32>) {
        let was_animating = self.animating;
        self.animating = animating;
        if !animating {
            self.next_due = None;
            return;
        }
        let Some(fps) = target_fps.filter(|fps| *fps > 0) else {
            self.next_due = None;
            return;
        };
        let interval = Duration::from_secs_f64(1.0 / fps as f64);
        let base = if was_animating {
            self.next_due.unwrap_or(now)
        } else {
            now
        };
        let mut next = base + interval;
        if next <= now {
            let period_nanos = interval.as_nanos().max(1);
            let periods = now.duration_since(next).as_nanos() / period_nanos + 1;
            next += interval.saturating_mul(periods.min(u32::MAX as u128) as u32);
        }
        self.next_due = Some(next);
    }

    pub fn animating(&self) -> bool {
        self.animating
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rect(left: i32) -> ScreenRect {
        ScreenRect {
            left,
            top: 0,
            right: left + 1920,
            bottom: 1080,
        }
    }

    fn monitor(left: i32, hz: u32) -> MonitorTarget {
        MonitorTarget {
            device: format!(r"\\.\DISPLAY{}", left),
            rect: rect(left),
            refresh_hz: hz,
        }
    }

    #[test]
    fn each_display_uses_its_own_cap_and_refresh() {
        assert_eq!(monitor_target_fps(160, None), Some(160));
        assert_eq!(monitor_target_fps(160, Some(60)), Some(60));
        assert_eq!(monitor_target_fps(60, Some(120)), Some(60));
        assert_eq!(monitor_target_fps(144, Some(120)), Some(120));
        assert_eq!(monitor_target_fps(0, Some(90)), Some(90));
        assert_eq!(monitor_target_fps(0, None), None);
    }

    #[test]
    fn loop_pacing_takes_the_fastest_currently_animating_display_limit() {
        let primary = monitor(0, 160);
        let secondary = monitor(1920, 144);
        let monitors = [primary.clone(), secondary.clone()];
        // Primary 30, secondary 120.
        let caps = [Some(30), Some(120)];

        assert_eq!(
            resolve_frame_pacing(&monitors, &caps, &[primary.rect], false),
            FramePacing::TimeLimit(30)
        );
        // Only secondary animates at 120, even though primary is configured slower.
        assert_eq!(
            resolve_frame_pacing(&monitors, &caps, &[secondary.rect], false),
            FramePacing::TimeLimit(120)
        );
        // Both animate: the loop runs at 120, while MonitorCadence keeps primary at 30.
        assert_eq!(
            resolve_frame_pacing(&monitors, &caps, &[primary.rect, secondary.rect], false),
            FramePacing::TimeLimit(120)
        );
        // Untracked render falls back to the conservative fastest allowed display.
        assert_eq!(
            resolve_frame_pacing(&monitors, &caps, &[], true),
            FramePacing::TimeLimit(120)
        );
        assert_eq!(max_allowed_fps(&monitors, &caps), Some(120));
    }

    #[test]
    fn follow_display_keeps_mixed_refresh_rates_independent() {
        let primary = monitor(0, 60);
        let secondary = monitor(1920, 160);
        let monitors = [primary.clone(), secondary.clone()];
        let caps = [None, None];

        assert_eq!(
            resolve_frame_pacing(&monitors, &caps, &[primary.rect], false),
            FramePacing::TimeLimit(60)
        );
        assert_eq!(
            resolve_frame_pacing(&monitors, &caps, &[secondary.rect], false),
            FramePacing::DisplaySync
        );
        assert_eq!(
            resolve_frame_pacing(&monitors, &caps, &[primary.rect, secondary.rect], false),
            FramePacing::DisplaySync
        );
        assert_eq!(max_allowed_fps(&monitors, &caps), Some(160));
    }

    #[test]
    fn mixed_explicit_and_follow_caps_resolve_per_monitor() {
        let primary = monitor(0, 160);
        let secondary = monitor(1920, 144);
        let monitors = [primary.clone(), secondary.clone()];
        // Primary capped 120, secondary follows its 144 Hz refresh.
        let caps = [Some(120), None];
        assert_eq!(
            resolve_frame_pacing(&monitors, &caps, &[primary.rect], false),
            FramePacing::TimeLimit(120)
        );
        assert_eq!(
            resolve_frame_pacing(&monitors, &caps, &[secondary.rect], false),
            FramePacing::TimeLimit(144)
        );
        assert_eq!(
            resolve_frame_pacing(&monitors, &caps, &[primary.rect, secondary.rect], false),
            FramePacing::TimeLimit(144)
        );
    }

    #[test]
    fn unknown_or_global_activity_falls_back_to_all_displays_and_empty_data_is_safe() {
        let primary = monitor(0, 60);
        let secondary = monitor(1920, 160);
        let unknown = rect(4000);
        let monitors = [primary.clone(), secondary.clone()];
        let caps = [None, None];

        assert_eq!(
            resolve_frame_pacing(&monitors, &caps, &[unknown], false),
            FramePacing::DisplaySync
        );
        assert_eq!(
            resolve_frame_pacing(&monitors, &[Some(90), Some(120)], &[unknown], false),
            FramePacing::TimeLimit(120)
        );
        assert_eq!(
            resolve_frame_pacing(&monitors, &caps, &[], true),
            FramePacing::DisplaySync
        );
        assert_eq!(
            resolve_frame_pacing(&[], &[], &[], false),
            FramePacing::DisplaySync
        );
    }

    #[test]
    fn cadence_keeps_slow_monitor_at_its_rate_on_a_faster_loop() {
        let base = Instant::now();
        let mut primary = MonitorCadence::default();
        let mut secondary = MonitorCadence::default();

        // Primary: 30 FPS; loop ticks at 120 FPS (8.333 ms) for one simulated second.
        let primary_target = Some(30);
        let secondary_target = Some(120);
        let first = primary.begin(base, primary_target, false).unwrap();
        assert!((first - 1.0 / 30.0).abs() < 0.0001);
        primary.finish(base, true, primary_target);
        let second_first = secondary.begin(base, secondary_target, false).unwrap();
        assert!((second_first - 1.0 / 120.0).abs() < 0.0001);
        secondary.finish(base, true, secondary_target);

        let mut primary_ticks = 1u32;
        let mut secondary_ticks = 1u32;
        for step in 1..=120u32 {
            let now = base + Duration::from_nanos(step as u64 * 8_333_333);
            if let Some(_dt) = primary.begin(now, primary_target, false) {
                primary_ticks += 1;
                primary.finish(now, true, primary_target);
            }
            if let Some(_dt) = secondary.begin(now, secondary_target, false) {
                secondary_ticks += 1;
                secondary.finish(now, true, secondary_target);
            }
        }
        assert!((29..=31).contains(&primary_ticks), "primary_ticks={primary_ticks}");
        assert!((119..=121).contains(&secondary_ticks), "secondary_ticks={secondary_ticks}");
    }

    #[test]
    fn cadence_wakes_idle_immediately_and_allows_unknown_refresh_every_loop() {
        let base = Instant::now();
        let mut cadence = MonitorCadence::default();
        let wake_dt = cadence.begin(base, Some(60), true).unwrap();
        assert!((wake_dt - 1.0 / 60.0).abs() < 0.0001);
        cadence.finish(base, true, Some(60));
        assert!(cadence.begin(base + Duration::from_millis(10), Some(60), false).is_none());
        let next = cadence.begin(base + Duration::from_millis(17), Some(60), false).unwrap();
        assert!(next > 0.01 && next <= 0.05);
        cadence.finish(base + Duration::from_millis(17), false, Some(60));
        assert!(!cadence.animating());
        // An idle monitor accepts the next tick immediately (hover/click starts instantly).
        assert!(cadence.begin(base + Duration::from_millis(18), Some(60), false).is_some());

        let mut unknown = MonitorCadence::default();
        assert!(unknown.begin(base, None, false).is_some());
        unknown.finish(base, true, None);
        for step in 1..=10 {
            let now = base + Duration::from_millis(step * 4);
            assert!(unknown.begin(now, None, false).is_some(), "step {step}");
            unknown.finish(now, true, None);
        }
    }
}
