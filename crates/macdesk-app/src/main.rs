#![windows_subsystem = "windows"]

mod actions;
mod frame_pacing;
mod raw_mouse;
mod shell_batch;
mod subtitle_api;
mod test_run;
mod text_caret;
mod updater_flow;
mod updater_ui;
mod views;
mod worker;
mod wechat;

use crate::actions::{is_known_beautify_preset, AppAction};
use crate::frame_pacing::{
    FramePacing, MonitorCadence, MonitorTarget, fastest_refresh_hz, max_allowed_fps,
    monitor_target_fps, resolve_frame_pacing,
};
use crate::views::dock::DockView;
use crate::views::island::DynamicIslandView;
use crate::views::menubar::MenuBarView;
use crate::views::overlays::{ActiveOverlay, OverlayHost};
use crate::views::popovers::{ActivePopover, PopoverHost};
use crate::views::settings::SettingsView;
use crate::views::stage_wall::{
    StageDisplaySlot, StageRenderTiming, StageWallView, stage_display_slots,
};
use crate::views::todo::{todo_clear_done, todo_delete_at};
use crate::views::widget_gallery::WidgetGalleryView;
use crate::views::widgets::{next_widget_accent, next_widget_size, WidgetsView};
use crate::updater_flow::{CheckSchedule, UpdateEvent, UpdateFlow};
use crate::updater_ui::{run_update_effects, update_install_blocker};
use crate::worker::{BackgroundRuntime, WorkerCommand, WorkerEvent};
use crossbeam_channel::unbounded;
use macdesk_core::ai_quota::{merge_ai_quota_providers, AiProviderQuota};
use macdesk_core::compatibility::{native_compatibility_app, native_system_surface, toggle_native_app};
use macdesk_core::config::{
    should_reserve_menubar_work_area, AiRelayConfig, ConfigStore, DockPin, HotCornersConfig,
    LaunchpadCategory, LyricsOnlineDecision, MacDeskConfig, SecondaryTaskbarMode, StageChainRule,
    WidgetItemConfig,
};
use macdesk_core::dock_metrics::{should_reserve_dock_work_area, ScreenRect};
use macdesk_core::island_model::format_net_speed_short;
use macdesk_core::logger::Logger;
use macdesk_core::state::{AppCatalogItem, AppSnapshot, UpdateStatus};
use macdesk_gfx::{
    clear_any_window_event, has_any_window_event, is_raw_mouse_sink_active,
    register_raw_mouse_sink, register_wts_session_notifications, take_dcomp_needs_commit,
    take_raw_mouse_flags, unregister_raw_mouse_sink, unregister_wts_session_notifications,
    GlassStyle, GpuDevice, RendererMode, Theme, WM_APP_TRAY, WM_APP_WAKE,
};
use macdesk_win32::drag_drop::start_file_drag_out;
use macdesk_win32::keyhook::{
    configure_hotkeys, reset_hook_state, set_fullscreen_bypass, set_native_compatibility_bypass, set_hotkey_wake_target,
    show_desktop_burst_active, spawn_keyboard_hook_thread, stop_keyboard_hook_thread, HotkeyEvent,
};
use macdesk_win32::launch::LaunchMode;
use macdesk_win32::net_stats::{query_self_telemetry, reclaim_idle_working_set, ProcessTelemetry};
use macdesk_win32::osd_suppress::{
    restart_osd_hook_for_explorer, set_taskbar_guard_hidden, stop_osd_hook_thread,
    suppress_win10_native_osd, CrashGuardHandle,
};
use macdesk_win32::peripherals::{has_sleeping_hid_peripherals, register_hid_device_notifications};
use macdesk_win32::traybridge::OwnTrayIcon;
use macdesk_win32::util::{
    friendly_app_name, open_explorer, open_recycle_bin, shell_open,
    show_in_folder, to_wide,
};
use macdesk_win32::updater::GITHUB_URL;
use macdesk_win32::windows::{
    close_window, copy_text_to_clipboard, get_cursor_pos, secondary_monitor_rects,
    get_primary_monitor_rects,
    monitor_modes,
    get_taskbar_auto_hide, is_any_mouse_button_down, is_window_foreground, minimize_window,
    power_action, primary_bottom_taskbar_height_px,
    refit_maximized_windows_to_work_area, relaunch_as_admin, restore_default_work_area,
    restore_original_system_state, set_gamma_brightness, set_keep_awake, set_night_shift,
    set_primary_work_area_insets, set_secondary_taskbars_hidden, set_taskbar_mode, set_taskbar_mode_explicit, show_desktop,
    snap_foreground_window, snapshot_original_system_state, toggle_pin_top, SnapLayout,
};
use std::collections::{HashMap, HashSet};
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{ERROR_ALREADY_EXISTS, GetLastError, HANDLE, WAIT_OBJECT_0};
use windows::Win32::Graphics::Dwm::DwmFlush;
use windows::Win32::System::Com::{COINIT_APARTMENTTHREADED, CoInitializeEx, CoUninitialize};
use windows::Win32::System::Threading::{
    CreateEventW, CreateMutexW, ResetEvent, SetEvent, WaitForSingleObject,
};
use windows::Win32::UI::HiDpi::{
    DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2, SetProcessDpiAwarenessContext,
};
use windows::Win32::UI::WindowsAndMessaging::{
    DispatchMessageW, MSG, MWMO_INPUTAVAILABLE, MsgWaitForMultipleObjectsEx, PM_REMOVE,
    PeekMessageW, QS_ALLINPUT, TranslateMessage, WM_QUIT,
};
use windows::core::PCWSTR;

fn secondary_stage_wall_monitors() -> Vec<ScreenRect> {
    let mut monitors: Vec<ScreenRect> = secondary_monitor_rects(false, false)
        .into_iter()
        .map(|(rect, _)| rect)
        .collect();
    monitors.sort_by_key(|m| (m.left, m.top, m.right, m.bottom));
    monitors.dedup();
    monitors
}

fn stage_monitor_is_primary(monitor: ScreenRect) -> bool {
    get_primary_monitor_rects().0 == monitor
}

fn stage_any_open(primary: &StageWallView, secondaries: &[StageWallView]) -> bool {
    primary.open || secondaries.iter().any(|wall| wall.open)
}

fn mark_stage_walls_dirty(primary: &mut StageWallView, secondaries: &mut [StageWallView]) {
    if primary.open {
        primary.invalidate_mount_verify();
        primary.dirty = true;
    }
    for wall in secondaries.iter_mut().filter(|wall| wall.open) {
        wall.invalidate_mount_verify();
        wall.dirty = true;
    }
}

fn format_monitor_refreshes(rates: &[MonitorTarget]) -> String {
    let mut sorted = rates.to_vec();
    sorted.sort_by_key(|monitor| (monitor.rect.left, monitor.rect.top));
    if sorted.is_empty() {
        return "未检测到".into();
    }
    sorted
        .iter()
        .map(|monitor| {
            format!(
                "{}x{}@{}Hz({},{})",
                monitor.rect.width(),
                monitor.rect.height(),
                monitor.refresh_hz,
                monitor.rect.left,
                monitor.rect.top
            )
        })
        .collect::<Vec<_>>()
        .join(" / ")
}

fn log_stage_render_timing(logger: &Logger, label: &str, timing: StageRenderTiming) {
    if timing.total_us >= 50_000 || timing.commit_us >= 50_000 {
        logger.warn(
            "perf",
            format!(
                "台前渲染分段[{label}]: total {:.0}ms | prep {:.0} | canvas {:.0} (draw {:.0}) | dwm {:.0} | reconcile {:.0} | commit {:.0}",
                timing.total_us as f32 / 1000.0,
                timing.prep_us as f32 / 1000.0,
                timing.canvas_us as f32 / 1000.0,
                timing.canvas_draw_us as f32 / 1000.0,
                timing.dwm_sync_us as f32 / 1000.0,
                timing.reconcile_us as f32 / 1000.0,
                timing.commit_us as f32 / 1000.0,
            ),
        );
    }
}

/// The primary cockpit lists every desktop window when it is the only cockpit. As soon as any
/// secondary cockpit is open, each open cockpit owns only the windows on its own display.
fn reconcile_stage_primary_filter(primary: &mut StageWallView, secondaries: &[StageWallView]) {
    primary.set_filter_to_monitor(secondaries.iter().any(|wall| wall.open));
}

fn open_secondary_stage_wall(
    monitor: ScreenRect,
    cfg: &MacDeskConfig,
    walls: &mut Vec<StageWallView>,
    own_hwnd_set: &mut HashSet<isize>,
    bg: &BackgroundRuntime,
    logger: &Logger,
) -> bool {
    if stage_monitor_is_primary(monitor) || walls.iter().any(|wall| wall.monitor_rect() == monitor) {
        return false;
    }
    match StageWallView::new_for_monitor(monitor) {
        Ok(mut wall) => {
            wall.open_with_config(cfg);
            let hwnd = wall.win.hwnd_isize();
            own_hwnd_set.insert(hwnd);
            bg.register_own_hwnd(hwnd);
            walls.push(wall);
            walls.sort_by_key(|wall| {
                let rect = wall.monitor_rect();
                (rect.left, rect.top, rect.right, rect.bottom)
            });
            true
        }
        Err(err) => {
            logger.warn(
                "stage_wall",
                format!("无法创建副屏台前驾驶舱 @{},{}: {err:#}", monitor.left, monitor.top),
            );
            false
        }
    }
}

fn remove_secondary_stage_wall(
    monitor: ScreenRect,
    walls: &mut Vec<StageWallView>,
    own_hwnd_set: &mut HashSet<isize>,
    bg: &BackgroundRuntime,
) -> bool {
    let Some(index) = walls.iter().position(|wall| wall.monitor_rect() == monitor) else {
        return false;
    };
    let mut wall = walls.remove(index);
    wall.close();
    let hwnd = wall.win.hwnd_isize();
    own_hwnd_set.remove(&hwnd);
    bg.unregister_own_hwnd(hwnd);
    true
}

/// After a display topology change, restore and release cockpits on monitors that disappeared.
/// Existing cockpits stay open; a topology change must never re-open a cockpit the user closed,
/// nor launch a linked cockpit that was not started by a primary launch.
fn close_disconnected_stage_walls(
    connected_secondaries: &[ScreenRect],
    walls: &mut Vec<StageWallView>,
    own_hwnd_set: &mut HashSet<isize>,
    bg: &BackgroundRuntime,
) {
    let mut index = 0;
    while index < walls.len() {
        if connected_secondaries.contains(&walls[index].monitor_rect()) {
            index += 1;
            continue;
        }
        let mut wall = walls.remove(index);
        wall.close();
        let hwnd = wall.win.hwnd_isize();
        own_hwnd_set.remove(&hwnd);
        bg.unregister_own_hwnd(hwnd);
    }
}

fn close_secondary_stage_walls(
    walls: &mut Vec<StageWallView>,
    own_hwnd_set: &mut HashSet<isize>,
    bg: &BackgroundRuntime,
) {
    for mut wall in walls.drain(..) {
        wall.close();
        let hwnd = wall.win.hwnd_isize();
        own_hwnd_set.remove(&hwnd);
        bg.unregister_own_hwnd(hwnd);
    }
}

/// Pairs each open cockpit with one open peer monitor for its card transfer button:
/// main → first open secondary; any secondary → primary monitor even when the primary
/// cockpit is closed (the window simply returns to the primary desktop in that case).
fn sync_stage_transfer_targets(
    primary: &mut StageWallView,
    secondaries: &mut [StageWallView],
) {
    let primary_rect = primary.monitor_rect();
    let primary_target = if primary.open {
        secondaries
            .iter()
            .find(|wall| wall.open)
            .map(|wall| wall.monitor_rect())
    } else {
        None
    };
    primary.set_transfer_target(primary_target);
    for wall in secondaries.iter_mut() {
        wall.set_transfer_target(wall.open.then_some(primary_rect));
    }
}

#[derive(Debug, Clone, PartialEq)]
enum StageTogglePlan {
    Noop,
    Close(ScreenRect),
    Open {
        trigger: ScreenRect,
        cascade: Vec<ScreenRect>,
    },
}

/// Resolve every automatic target reachable from `trigger_idx` under the selected chain mode.
/// Presets are role-based so they adapt to any number of connected displays; custom rules are a
/// directed graph and are traversed transitively (cycles launch each screen once). The traversal
/// intentionally does not stop at screens that happen to be open already: rules describe what a
/// launch reaches, independent of the transient open/closed state of intermediates.
fn stage_chain_cascade(
    slots: &[StageDisplaySlot],
    trigger_idx: usize,
    chain_mode: &str,
    chain_rules: &[StageChainRule],
) -> Vec<ScreenRect> {
    let mut reached = vec![false; slots.len()];
    reached[trigger_idx] = true;
    match chain_mode {
        "primary_all" if slots[trigger_idx].is_primary => {
            for (index, slot) in slots.iter().enumerate() {
                if !slot.is_primary {
                    reached[index] = true;
                }
            }
        }
        "custom" => {
            let mut queue = vec![trigger_idx];
            let mut cursor = 0usize;
            while cursor < queue.len() {
                let from = queue[cursor];
                cursor += 1;
                for (to, slot) in slots.iter().enumerate() {
                    if reached[to] {
                        continue;
                    }
                    if chain_rules
                        .iter()
                        .any(|rule| rule.from == slots[from].id && rule.to == slot.id)
                    {
                        reached[to] = true;
                        queue.push(to);
                    }
                }
            }
        }
        // A secondary launch never summons primary/siblings in the primary_all preset;
        // independent has no outgoing edges.
        _ => {}
    }
    slots
        .iter()
        .enumerate()
        .filter(|(index, _)| *index != trigger_idx && reached[*index])
        .map(|(_, slot)| slot.rect)
        .collect()
}

/// Pure launch matrix for one screen toggle. Closing always affects only the selected cockpit;
/// opening resolves the chain from the selected display under the active mode.
fn plan_stage_toggle(
    target: ScreenRect,
    slots: &[StageDisplaySlot],
    open_rects: &[ScreenRect],
    chain_mode: &str,
    chain_rules: &[StageChainRule],
) -> StageTogglePlan {
    let Some(index) = slots.iter().position(|slot| slot.rect == target) else {
        // A stale button/hotkey target (for example a monitor unplugged a moment ago) must not
        // accidentally fall back to launching the primary cockpit.
        return StageTogglePlan::Noop;
    };
    if open_rects.contains(&target) {
        return StageTogglePlan::Close(target);
    }
    StageTogglePlan::Open {
        trigger: target,
        cascade: stage_chain_cascade(slots, index, chain_mode, chain_rules),
    }
}

fn plan_stage_toggle_for_current_topology(
    target: ScreenRect,
    cfg: &MacDeskConfig,
    primary: &StageWallView,
    secondaries: &[StageWallView],
) -> StageTogglePlan {
    let slots = stage_display_slots();
    let mut open_rects = Vec::with_capacity(secondaries.len() + 1);
    if primary.open {
        open_rects.push(primary.monitor_rect());
    }
    open_rects.extend(
        secondaries
            .iter()
            .filter(|wall| wall.open)
            .map(StageWallView::monitor_rect),
    );
    plan_stage_toggle(
        target,
        &slots,
        &open_rects,
        cfg.stage_wall.effective_chain_mode(),
        &cfg.stage_wall.chain_rules,
    )
}

fn apply_stage_toggle_plan(
    plan: StageTogglePlan,
    cfg: &MacDeskConfig,
    primary: &mut StageWallView,
    secondaries: &mut Vec<StageWallView>,
    own_hwnd_set: &mut HashSet<isize>,
    bg: &BackgroundRuntime,
    logger: &Logger,
) {
    let mut opened = false;
    match plan {
        StageTogglePlan::Noop => return,
        StageTogglePlan::Close(monitor) => {
            if stage_monitor_is_primary(monitor) {
                if primary.open {
                    let close_started = Instant::now();
                    primary.close();
                    logger.info(
                        "stage",
                        format!(
                            "台前驾驶舱[主屏] -> 关闭（其他已打开的屏保持）close_ms={:.1}",
                            close_started.elapsed().as_secs_f32() * 1000.0
                        ),
                    );
                }
            } else {
                let close_started = Instant::now();
                if remove_secondary_stage_wall(monitor, secondaries, own_hwnd_set, bg) {
                    logger.info(
                        "stage",
                        format!(
                            "台前驾驶舱[副屏 @{},{}] -> 关闭（其他已打开的屏保持）close_ms={:.1}",
                            monitor.left,
                            monitor.top,
                            close_started.elapsed().as_secs_f32() * 1000.0
                        ),
                    );
                }
            }
        }
        StageTogglePlan::Open { trigger, cascade } => {
            let slots = stage_display_slots();
            let mut newly_opened = 0usize;
            for monitor in std::iter::once(trigger).chain(cascade) {
                let already_open = if stage_monitor_is_primary(monitor) {
                    primary.open
                } else {
                    secondaries
                        .iter()
                        .any(|wall| wall.open && wall.monitor_rect() == monitor)
                };
                if already_open {
                    continue;
                }
                let did_open = if stage_monitor_is_primary(monitor) {
                    primary.open_with_config(cfg);
                    true
                } else {
                    open_secondary_stage_wall(
                        monitor,
                        cfg,
                        secondaries,
                        own_hwnd_set,
                        bg,
                        logger,
                    )
                };
                if did_open {
                    opened = true;
                    newly_opened += 1;
                }
            }
            if newly_opened > 0 {
                let slot_label = slots
                    .iter()
                    .find(|slot| slot.rect == trigger)
                    .map(|slot| slot.label.as_str())
                    .unwrap_or("目标屏");
                logger.info(
                    "stage",
                    format!(
                        "台前驾驶舱[{slot_label}] -> 打开（连锁共新开 {newly_opened} 块）"
                    ),
                );
            }
        }
    }
    reconcile_stage_primary_filter(primary, secondaries);
    sync_stage_transfer_targets(primary, secondaries);
    if opened {
        bg.send(WorkerCommand::LoadDownloads);
    }
}

/// Keeps at most one hidden-in-place live Dock preview worker alive for the current hovered app.
/// This is the opt-in "最小化窗口动态预览（实验性）" path; with the switch off it does nothing
/// and Dock previews stay on the normal static-frame/DWM path.
fn reconcile_dock_live_previews(
    cfg: &MacDeskConfig,
    snap: &AppSnapshot,
    active: &ActivePopover,
    session_locked: bool,
    live: &mut HashSet<isize>,
    attempted: &mut HashSet<isize>,
    bg: &BackgroundRuntime,
) -> bool {
    let enabled = cfg.dock.show_preview
        && cfg.dock.experimental_live_minimized
        && !session_locked
        && !snap.shell_suspended();
    let deck: Vec<isize> = if enabled {
        match active {
            ActivePopover::DockPreview { hwnds, .. } => {
                hwnds.iter().take(5).map(|(hwnd, _, _)| *hwnd).collect()
            }
            _ => Vec::new(),
        }
    } else {
        Vec::new()
    };

    let mut changed = false;
    live.retain(|hwnd| {
        if deck.contains(hwnd) {
            true
        } else {
            bg.send(WorkerCommand::StopDockLivePreview(*hwnd));
            changed = true;
            false
        }
    });
    attempted.retain(|hwnd| deck.contains(hwnd));

    // Start only one live source at a time. Multiple minimized Electron windows being
    // restored simultaneously was the main cause of visible window churn.
    if live.is_empty() {
        for hwnd in deck {
            if attempted.contains(&hwnd) {
                continue;
            }
            let Some(win) = snap.windows.iter().find(|window| window.hwnd == hwnd) else {
                continue;
            };
            if !win.minimized
                || win.pid == 0
                || native_compatibility_app(&cfg.compatibility, &win.exe_path)
                || !macdesk_win32::window_preview::supports_live_minimized_preview(&win.exe_path)
            {
                continue;
            }
            bg.send(WorkerCommand::StartDockLivePreview {
                hwnd,
                pid: win.pid,
            });
            live.insert(hwnd);
            changed = true;
            break;
        }
    }
    changed
}

/// Restores a hidden live-preview source before the user focuses, minimizes or closes it.
fn stop_dock_live_preview(
    hwnd: isize,
    live: &mut HashSet<isize>,
    attempted: &mut HashSet<isize>,
    bg: &BackgroundRuntime,
) {
    if live.remove(&hwnd) {
        macdesk_win32::window_preview::restore_offscreen_preview(hwnd);
        bg.send(WorkerCommand::StopDockLivePreview(hwnd));
        attempted.insert(hwnd);
    }
}

/// Host-side state for one hidden-in-place Stage live capture (minimized Chromium/Electron
/// card whose restore rect the requesting cockpit cannot cover).
#[derive(Clone, Copy)]
struct StageHiddenLiveState {
    pid: u32,
    started: bool,
    frames: u64,
    failures: u32,
    retry_at: Option<Instant>,
}

/// Keeps the worker's hidden-in-place capture threads in sync with the Stage cards that need
/// them. Runs before a Stage render (to detach any capture whose window is about to be mounted
/// as a real hero window) and again right after rendering (to start/stop captures for the new
/// card layout). Stopping restores the layered source synchronously before the Stop command, so
/// a window about to be mounted as a real window is never left alpha-0/transparent.
fn reconcile_stage_hidden_live(
    cfg: &MacDeskConfig,
    primary: &mut StageWallView,
    secondaries: &mut [StageWallView],
    session_locked: bool,
    active: &mut HashMap<isize, StageHiddenLiveState>,
    bg: &BackgroundRuntime,
) {
    let enabled = cfg.stage_wall.experimental_live_previews && !session_locked;
    let mut desired: HashMap<isize, u32> = HashMap::new();
    if enabled {
        for wall in std::iter::once(&*primary).chain(secondaries.iter()) {
            if wall.open {
                for (&hwnd, &pid) in wall.hidden_live_wanted() {
                    desired.entry(hwnd).or_insert(pid);
                }
            }
        }
    }
    // Any card about to become a real window must first leave the hidden-in-place state.
    let mut about_to_mount: Vec<isize> = Vec::new();
    for wall in std::iter::once(&*primary).chain(secondaries.iter()) {
        if wall.open {
            if let Some(hwnd) = wall.pending_real_mount_hwnd() {
                about_to_mount.push(hwnd);
            }
        }
    }
    for hwnd in &about_to_mount {
        desired.remove(hwnd);
    }
    let to_stop: Vec<isize> = active
        .keys()
        .filter(|hwnd| !desired.contains_key(hwnd))
        .copied()
        .collect();
    for hwnd in to_stop {
        macdesk_win32::window_preview::restore_offscreen_preview(hwnd);
        bg.send(WorkerCommand::StopStageHiddenLive(hwnd));
        active.remove(&hwnd);
        for wall in std::iter::once(&mut *primary).chain(secondaries.iter_mut()) {
            wall.clear_hidden_live_frame(hwnd);
        }
    }
    if !enabled {
        return;
    }
    let now = Instant::now();
    let mut wanted: Vec<(isize, u32)> = desired.into_iter().collect();
    wanted.sort_unstable_by_key(|&(hwnd, _)| hwnd);
    for (hwnd, pid) in wanted {
        if let Some(state) = active.get_mut(&hwnd) {
            if state.pid != pid {
                macdesk_win32::window_preview::restore_offscreen_preview(hwnd);
                bg.send(WorkerCommand::StopStageHiddenLive(hwnd));
                active.remove(&hwnd);
            } else if state.started {
                continue;
            } else if state.retry_at.is_some_and(|at| at > now) {
                continue;
            }
        }
        let state = active.entry(hwnd).or_insert(StageHiddenLiveState {
            pid,
            started: false,
            frames: 0,
            failures: 0,
            retry_at: None,
        });
        state.pid = pid;
        state.started = true;
        state.retry_at = None;
        bg.send(WorkerCommand::StartStageHiddenLive { hwnd, pid });
    }
}

/// After an explicit cross-monitor transfer, do not wait for the worker's next debounced
/// snapshot: re-scan synchronously so both cockpits render the new ownership immediately.
fn refresh_snapshot_after_stage_transfer(
    snap: &mut AppSnapshot,
    cfg: &MacDeskConfig,
    own_hwnd_set: &HashSet<isize>,
    dpi_scale: f32,
) {
    let dpi = dpi_scale.max(0.5);
    let top_bar_h = if should_reserve_menubar_work_area(&cfg.menubar) {
        (32.0 * dpi).round() as i32
    } else {
        0
    };
    let dock_zone_h = ((cfg.dock.icon_size + cfg.dock.bottom_offset + 24.0) * dpi)
        .round() as i32;
    let fresh = macdesk_win32::windows::scan_desktop_windows(own_hwnd_set, top_bar_h, dock_zone_h);
    snap.windows = fresh.windows;
}

fn main() {
    if let Err(err) = run() {
        eprintln!("MacDesk Native fatal error: {err:#}");
        std::process::exit(1);
    }
}

fn append_launchpad_apps(catalog: &mut Vec<AppCatalogItem>, paths: &[String]) {
    for path in paths {
        if !catalog.iter().any(|app| app.path.eq_ignore_ascii_case(path)) {
            catalog.push(AppCatalogItem {
                name: Path::new(path).file_stem().and_then(|stem| stem.to_str())
                    .unwrap_or(path).to_string(),
                path: path.clone(),
                icon_key: path.clone(),
            });
        }
    }
}

// A toast often has no process identity. Never pick an arbitrary account.
fn wechat_alert_action(pid: u32, snap: &AppSnapshot) -> AppAction {
    let matches = |owner: u32, path: &str| {
        (pid == 0 || owner == pid)
            && macdesk_win32::windows::tray_chat_group_for_exe_path(path) == Some("wechat")
    };
    let mut windows = snap.windows.iter().filter(|win| matches(win.pid, &win.exe_path)
        && macdesk_win32::windows::window_belongs_to_process(win.hwnd, win.pid));
    let mut tray = snap.tray_items.iter().filter(|item| matches(item.pid, &item.exe_path)
        && macdesk_win32::windows::window_belongs_to_process(item.hwnd, item.pid));
    let window = windows.next();
    let item = tray.next();
    if tray.next().is_none() {
        if let Some(item) = item {
            if window.into_iter().chain(windows.clone()).all(|w| w.pid == item.pid) {
                return AppAction::TrayDoubleClick { item: item.clone() };
            }
        }
        if let Some(win) = window {
            if item.is_none() && windows.next().is_none() {
                return AppAction::FocusWindow(win.hwnd);
            }
        }
    }
    AppAction::ToggleNotifications(0.0)
}

fn mark_docks_dirty(primary: &mut DockView, secondary: &mut [DockView]) {
    primary.dirty = true;
    for dock in secondary {
        dock.dirty = true;
    }
}

fn media_track(media: &macdesk_core::state::MediaState) -> (String, String, String) {
    (media.app_name.clone(), media.title.clone(), media.artist.clone())
}

/// Re-tags window-activating actions with the display they were issued from, so Dock preview decks
/// and Dock right-click menus behave like the Dock icons themselves (a click here opens there).
fn wrap_actions_on_monitor(actions: &mut [AppAction], monitor: ScreenRect, bottom_inset: i32) {
    for action in actions {
        let window_action = matches!(
            action,
            AppAction::LaunchPath(_)
                | AppAction::LaunchNewInstance(_)
                | AppAction::OpenFinder
                | AppAction::OpenDownloadsFolder
                | AppAction::FocusWindow(_)
                | AppAction::MinimizeWindow(_)
                | AppAction::CycleAppWindow { .. }
                | AppAction::ToggleStageWall
        );
        if window_action {
            let inner = std::mem::replace(action, AppAction::ClosePopovers);
            *action = AppAction::DockOnMonitor {
                monitor,
                bottom_inset,
                action: Box::new(inner),
            };
        }
    }
}

const BACKDROP_SETTLE_DELAY: Duration = Duration::from_millis(160);
const GPU_TRIM_IDLE_DELAY: Duration = Duration::from_millis(1500);
const GPU_TRIM_MIN_INTERVAL: Duration = Duration::from_secs(10);
const LOW_MEMORY_IDLE_DELAY: Duration = Duration::from_secs(20);
const LOW_MEMORY_RECLAIM_INTERVAL: Duration = Duration::from_secs(90);
const LOW_MEMORY_WORKING_SET_MIB: f32 = 36.0;

fn shared_shell_icon(key: &str, cfg: &MacDeskConfig, snap: &AppSnapshot) -> bool {
    key.starts_with("win11:") || key.starts_with("sys:")
        || cfg.pins.iter().any(|pin| pin.path.eq_ignore_ascii_case(key))
        || snap.windows.iter().any(|window| window.exe_path.eq_ignore_ascii_case(key))
        || snap.tray_items.iter().any(|item| item.icon_key == key || item.exe_path.eq_ignore_ascii_case(key))
}

fn gpu_trim_deadline(
    pending: bool,
    panel_open: bool,
    last_activity: Instant,
    last_trim: Option<Instant>,
) -> Option<Instant> {
    if !pending || panel_open {
        return None;
    }
    let idle_until = last_activity + GPU_TRIM_IDLE_DELAY;
    Some(last_trim.map_or(idle_until, |time| idle_until.max(time + GPU_TRIM_MIN_INTERVAL)))
}

// All versions use the existence of this named object as the single-instance lock.
// Close duplicate handles immediately so the last exiting instance can release it.
fn acquire_instance(name: &str, timeout: Duration) -> anyhow::Result<Option<OwnedHandle>> {
    let name = to_wide(name);
    let deadline = Instant::now() + timeout;
    loop {
        let handle = unsafe { CreateMutexW(None, false, PCWSTR(name.as_ptr()))? };
        let exists = unsafe { GetLastError() } == ERROR_ALREADY_EXISTS;
        // SAFETY: CreateMutexW returned a fresh handle owned by this caller.
        let handle = unsafe { OwnedHandle::from_raw_handle(handle.0) };
        if !exists {
            return Ok(Some(handle));
        }
        drop(handle);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Ok(None);
        }
        std::thread::sleep(remaining.min(Duration::from_millis(100)));
    }
}

// A duplicate launch can request exactly one action, even while the first window is
// still being constructed. Create the event before competing for the instance mutex.
struct SettingsRequest(OwnedHandle);

impl SettingsRequest {
    fn new(instance: &str) -> anyhow::Result<Self> {
        let name = to_wide(&format!("{instance}_OpenSettings"));
        let event = unsafe { CreateEventW(None, true, false, PCWSTR(name.as_ptr()))? };
        // SAFETY: CreateEventW returned an owned handle, including on an existing event.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(event.0) }))
    }

    fn handle(&self) -> HANDLE {
        HANDLE(self.0.as_raw_handle())
    }

    fn send(&self) -> windows::core::Result<()> {
        unsafe { SetEvent(self.handle()) }
    }

    fn take(&self) -> windows::core::Result<bool> {
        // A manual-reset event stays signaled through the idle wait. Bursts of launches
        // before the next frame coalesce into one request to raise the same window.
        unsafe {
            if WaitForSingleObject(self.handle(), 0) == WAIT_OBJECT_0 {
                ResetEvent(self.handle())?;
                return Ok(true);
            }
        }
        Ok(false)
    }
}

// Elevate before creating the desktop shell. Only forward known, validated flags.
fn admin_start_args(args: &[String], renderer: Option<RendererMode>) -> String {
    let mut params = String::from("--admin-requested");
    if args.iter().any(|arg| arg == "--relaunch") { params.push_str(" --relaunch"); }
    if args.iter().any(|arg| arg == "--settings") {
        params.push_str(" --settings");
    }
    match renderer {
        Some(RendererMode::Warp) => params.push_str(" --renderer=warp"),
        Some(RendererMode::LowMemory) => params.push_str(" --renderer=low-memory"),
        Some(RendererMode::MatchedHardware) => params.push_str(" --renderer=hw"),
        None => {}
    }
    params
}

fn request_admin_on_start(cfg: &MacDeskConfig, args: &[String], elevated: bool, testing: bool) -> bool {
    cfg.start_as_admin && !elevated && !testing
        && !args.iter().any(|arg| matches!(arg.as_str(), "--standard" | "--admin-requested"))
}

fn recover_settings_on_start(cfg: &MacDeskConfig, first_launch: bool, relaunch: bool) -> bool {
    // Existing Run entries have no separate login switch. Keep login and updates quiet.
    !first_launch && !relaunch && !cfg.launch_at_login && !cfg.menubar.enabled && !cfg.dock.enabled
}

fn queue_save_cfg(bg: &BackgroundRuntime, store: &ConfigStore) {
    bg.send(WorkerCommand::SaveConfigDisk {
        dir: store.data_dir().to_path_buf(),
        cfg: Box::new(store.data.clone()),
    });
}

/// Produce a shareable diagnostic copy without putting relay or proxy secrets
/// on the clipboard. The on-disk config remains untouched for local backup.
fn redact_config_secrets(value: &mut serde_json::Value) {
    match value {
        serde_json::Value::Object(map) => {
            for (key, child) in map.iter_mut() {
                let sensitive = matches!(
                    key.to_ascii_lowercase().as_str(),
                    "apikey" | "proxysecret" | "token" | "password" | "secret"
                );
                if sensitive {
                    *child = serde_json::Value::String("<已隐藏>".into());
                } else {
                    redact_config_secrets(child);
                }
            }
        }
        serde_json::Value::Array(items) => {
            for child in items {
                redact_config_secrets(child);
            }
        }
        _ => {}
    }
}

fn run() -> anyhow::Result<()> {
    // 1. Per-Monitor DPI v2 & STA COM init for Direct2D/DirectWrite/OLE
    let com_initialized = unsafe {
        let _ = SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2);
        CoInitializeEx(None, COINIT_APARTMENTTHREADED).is_ok()
    };
    struct MainComGuard(bool);
    impl Drop for MainComGuard {
        fn drop(&mut self) {
            if self.0 {
                unsafe {
                    CoUninitialize();
                }
            }
        }
    }
    let _main_com_guard = MainComGuard(com_initialized);

    let args: Vec<String> = std::env::args().collect();
    if args.len() == 2 && args[1] == shell_batch::ARG {
        return shell_batch::serve();
    }
    let test_run = test_run::TestRun::parse(&args[1..])?;
    let smoke_test_secs = test_run.smoke_secs;
    let bench_dock = test_run.bench_dock;
    let desktop_test = test_run.desktop;
    let is_test_run = test_run.isolated();
    let cli_renderer_mode = args
        .iter()
        .find_map(|a| a.strip_prefix("--renderer=").and_then(RendererMode::from_str_opt))
        .or_else(|| {
            args.windows(2)
                .find(|w| w[0] == "--renderer")
                .and_then(|w| RendererMode::from_str_opt(&w[1]))
        });
    let explicit_settings = args.iter().any(|a| a == "--settings");
    let relaunch = args.iter().any(|a| a == "--relaunch");
    let wait_relaunch = relaunch || args.iter().any(|a| a == "--admin-requested");

    // 2. Single-instance OS mutex (isolated for automated benchmark / smoke runs so live shell stays untouched!)
    let data_dir = test_run.data_dir(ConfigStore::default_data_dir())?;
    let mutex_str = if is_test_run {
        // Only isolated runs sharing the same canonical test profile can notify one another.
        use std::hash::{DefaultHasher, Hash, Hasher};
        let mut hash = DefaultHasher::new();
        data_dir.hash(&mut hash);
        format!("Local\\MacDeskRS_Bench_{:016x}", hash.finish())
    } else {
        "Local\\MacDeskRS_SingleInstance_v2".to_string()
    };
    let settings_request = SettingsRequest::new(&mutex_str)?;
    let timeout = if wait_relaunch { Duration::from_secs(120) } else { Duration::ZERO };
    let Some(_instance_mutex) = acquire_instance(&mutex_str, timeout)? else {
        anyhow::ensure!(!wait_relaunch, "等待旧版本退出超时");
        if !desktop_test {
            settings_request.send()?;
        }
        return Ok(());
    };

    if is_test_run {
        macdesk_win32::wallpapers::isolate_wallpapers(&data_dir)?;
    }
    let mut cfg_store = ConfigStore::load_from(data_dir)?;
    if request_admin_on_start(
        &cfg_store.data, &args, macdesk_win32::windows::is_current_process_elevated(),
        is_test_run || desktop_test,
    ) && relaunch_as_admin(&admin_start_args(&args, cli_renderer_mode)) {
        // The child waits for this instance's lock. On UAC cancellation keep
        // running here with standard rights, without a second prompt.
        return Ok(());
    }
    let open_settings_on_start = explicit_settings
        || (!desktop_test
            && recover_settings_on_start(
                &cfg_store.data,
                cfg_store.is_first_launch,
                relaunch,
            ));
    let logger = Arc::new(Logger::new(
        cfg_store.data_dir().join("logs"),
        cfg_store.data.logging.debug,
    ));

    // Crash-safe panic hook: restore native Windows taskbar FIRST (before any disk I/O that could
    // fail or lock) and then write the panic location to the log file!
    if !is_test_run {
        let panic_logger = logger.clone();
        std::panic::set_hook(Box::new(move |info| {
            set_taskbar_guard_hidden(false);
            set_secondary_taskbars_hidden(false);
            set_taskbar_mode_explicit("normal", false);
            let loc = info
                .location()
                .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
                .unwrap_or_else(|| "unknown".into());
            let payload = info
                .payload()
                .downcast_ref::<&str>()
                .copied()
                .or_else(|| info.payload().downcast_ref::<String>().map(|s| s.as_str()))
                .unwrap_or("panic");
            panic_logger.error("panic", format!("Fatal panic at {loc}: {payload}"));
        }));
    }

    // Durable preview-lease sweep: the guard's shared table only survives a single MacDesk
    // crash. If both processes died together (or power was lost), restore still-matching
    // windows from the data-directory mirror before any UI/worker can publish a new lease.
    macdesk_win32::window_preview::set_preview_lease_data_dir(cfg_store.data_dir());
    let preview_lease_sweep = macdesk_win32::window_preview::recover_persisted_previews();
    if !preview_lease_sweep.is_empty() {
        logger.info(
            "preview",
            format!(
                "persisted preview lease sweep: restored={} dropped={} pending={}",
                preview_lease_sweep.restored,
                preview_lease_sweep.dropped,
                preview_lease_sweep.pending
            ),
        );
    }

    if cfg_store.data.original.is_none() {
        let orig = snapshot_original_system_state();
        let _ = cfg_store.save_original_once(orig);
    }
    if cfg_store.data.pins.is_empty() && cfg_store.data.first_run {
        cfg_store.data.pins = macdesk_win32::apps::discover_default_pins();
        cfg_store.data.first_run = false;
        let _ = cfg_store.save();
    }

    // 4. Spawn standalone Crash Guard watchdog (skipped during isolated benchmark runs)
    let orig_autohide = cfg_store
        .data
        .original
        .as_ref()
        .map(|o| o.taskbar_auto_hide)
        .unwrap_or(false);
    let mut guard = if is_test_run {
        // Isolated smoke/benchmark runs intentionally skip `macdesk-guard.exe`. Give their
        // opt-in preview smoke paths an explicit in-process lease table; production launches
        // always use the real guard handshake (and fail closed if it is unavailable).
        let installed = macdesk_win32::window_preview::install_test_lease_harness();
        logger.info(
            "preview",
            format!(
                "isolated test run: in-process preview lease harness installed={installed} (not crash-safe)"
            ),
        );
        None
    } else {
        Some(CrashGuardHandle::spawn(orig_autohide))
    };

    // 5. Create shared singleton rendering device (WARP default or display-matched single GPU via CLI/Settings)
    let renderer_mode = cli_renderer_mode
        .or_else(|| RendererMode::from_str_opt(&cfg_store.data.renderer))
        .unwrap_or(RendererMode::Warp);
    let mut gpu = GpuDevice::new_with_mode(renderer_mode)?;
    let low_memory = gpu.renderer_mode == RendererMode::LowMemory;
    logger.info(
        "boot",
        format!(
            "MacDesk Native v{} starting | renderer={} | exe={} | {}",
            env!("CARGO_PKG_VERSION"),
            gpu.renderer_name,
            std::env::current_exe()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|_| "unknown".into()),
            GITHUB_URL
        ),
    );
    let (mut mon_rect, _) = get_primary_monitor_rects();
    let mut screen_w = mon_rect.width().max(1280);
    let mut screen_h = mon_rect.height().max(720);

    // 6. Create all DirectComposition views (Popovers/Overlays/Settings stay hidden = 0 VRAM until opened!)
    let mut menubar = MenuBarView::new(screen_w, screen_h)?;
    let mut secondary_menubars = Vec::<MenuBarView>::new();
    let init_dpi = menubar.win.dpi_scale.max(0.5);
    gpu.set_screen_logical_size(screen_w as f32 / init_dpi, screen_h as f32 / init_dpi);
    let pin_keys: Vec<String> = cfg_store.data.pins.iter().map(|p| p.path.clone()).collect();
    gpu.set_pinned_icon_keys(&pin_keys);
    let mut dock = DockView::new_for_monitor(mon_rect, &cfg_store.data.dock, false)?;
    let mut secondary_docks = Vec::<DockView>::new();
    let mut island = DynamicIslandView::new(screen_w)?;
    let mut widgets = WidgetsView::new(screen_w, screen_h, &cfg_store.data)?;
    widgets.test_windows = is_test_run && args.iter().any(|arg| arg == "--test-widgets");
    let mut popovers = PopoverHost::new(screen_w, screen_h)?;
    let mut overlays = OverlayHost::new(screen_w, screen_h)?;
    let mut stage_wall = StageWallView::new(screen_w, screen_h)?;
    let mut secondary_stage_walls = Vec::<StageWallView>::new();
    let mut widget_gallery = WidgetGalleryView::new(screen_w, screen_h)?;
    let mut settings = SettingsView::new()?;
    settings.restore_window_size(&cfg_store.data);
    if is_test_run && args.iter().any(|arg| arg == "--test-shell") {
        menubar.win.expose_test_window();
        island.win.expose_test_window();
        dock.win.expose_test_window();
        popovers.win.expose_test_window();
        overlays.win.expose_test_window();
    }
    if (is_test_run || desktop_test) && open_settings_on_start {
        // Expose only the isolated settings test window to native accessibility tools.
        // Normal desktop surfaces remain tool windows and keep their existing behavior.
        unsafe {
            use windows::Win32::UI::WindowsAndMessaging::{
                GetWindowLongPtrW, SetWindowLongPtrW, GWL_EXSTYLE, WS_EX_APPWINDOW, WS_EX_TOOLWINDOW,
            };
            let hwnd = settings.win.hwnd();
            let style = GetWindowLongPtrW(hwnd, GWL_EXSTYLE);
            SetWindowLongPtrW(hwnd, GWL_EXSTYLE,
                (style & !(WS_EX_TOOLWINDOW.0 as isize)) | WS_EX_APPWINDOW.0 as isize);
        }
        overlays.win.expose_test_window();
        popovers.win.expose_test_window();
    }

    // Register zero-polling Win32 Raw Input mouse sink & WTS session lock/unlock notifications on MenuBar HWND
    register_raw_mouse_sink(menubar.win.hwnd());
    let wts_registered = if is_test_run {
        false
    } else {
        register_wts_session_notifications(menubar.win.hwnd())
    };
    let _hid_notify_guard = if is_test_run {
        None
    } else {
        register_hid_device_notifications(menubar.win.hwnd_isize())
    };
    set_hotkey_wake_target(menubar.win.hwnd_isize(), WM_APP_WAKE);

    // Own system tray icon hosted on MenuBar HWND (recreated automatically if explorer.exe restarts!)
    let mut own_tray = if is_test_run {
        None
    } else {
        Some(OwnTrayIcon::add(
            menubar.win.hwnd(),
            WM_APP_TRAY,
            "MacDesk Native (Rust 180Hz)",
        ))
    };

    // Apply initial system preferences safely
    if cfg_store.data.taskbar.mode != "normal" && !is_test_run {
        set_taskbar_mode(&cfg_store.data.taskbar.mode);
    }
    let sync_taskbar_lift = |dock: &mut DockView, popovers: &mut PopoverHost| {
        let lift = primary_bottom_taskbar_height_px();
        dock.set_taskbar_lift_px(lift);
        popovers.set_taskbar_lift_px(lift);
    };
    if !is_test_run {
        sync_taskbar_lift(&mut dock, &mut popovers);
    }
    // Reserve top MenuBar + bottom Dock work areas cleanly so maximized windows NEVER lose their
    // titlebars, search bars, or top-right minimize/maximize/close buttons!
    let mut own_hwnd_set: HashSet<isize> = [
        menubar.win.hwnd_isize(),
        dock.win.hwnd_isize(),
        island.win.hwnd_isize(),
        popovers.win.hwnd_isize(),
        overlays.win.hwnd_isize(),
        stage_wall.win.hwnd_isize(),
        widget_gallery.win.hwnd_isize(),
        settings.win.hwnd_isize(),
    ]
    .into_iter()
    .collect();

    let sync_appbars = |cfg: &macdesk_core::config::MacDeskConfig,
                        dpi_s: f32,
                        own: &HashSet<isize>,
                        refit: bool,
                        native_compatibility: bool| {
        if native_compatibility {
            restore_default_work_area(get_taskbar_auto_hide());
            return;
        }
        let top_px = if should_reserve_menubar_work_area(&cfg.menubar) {
            (32.0 * dpi_s).round() as i32
        } else {
            0
        };
        let bottom_px = if should_reserve_dock_work_area(&cfg.dock, false, &cfg.taskbar.mode) {
            ((cfg.dock.icon_size + cfg.dock.bottom_offset + 22.0) * dpi_s).round() as i32
        } else {
            0
        };
        let preserve_tb = cfg.taskbar.mode == "normal";
        let changed = set_primary_work_area_insets(top_px, bottom_px, preserve_tb);
        if refit || changed {
            refit_maximized_windows_to_work_area(own, &cfg.compatibility);
        }
    };

    if !is_test_run {
        // Set work-area inset immediately (zero-broadcast SPI_SETWORKAREA flags=0) WITHOUT
        // triggering a duplicate refit storm before Frame 1 renders! A single gentle staggered
        // refit runs once at +220ms ONLY for pre-existing maximized windows overlapping MenuBar.
        let dpi_s = menubar.win.dpi_scale;
        let top_px = if should_reserve_menubar_work_area(&cfg_store.data.menubar) {
            (32.0 * dpi_s).round() as i32
        } else {
            0
        };
        let bottom_px =
            if should_reserve_dock_work_area(&cfg_store.data.dock, false, &cfg_store.data.taskbar.mode)
            {
                ((cfg_store.data.dock.icon_size + cfg_store.data.dock.bottom_offset + 22.0) * dpi_s)
                    .round() as i32
            } else {
                0
            };
        let _ = set_primary_work_area_insets(
            top_px,
            bottom_px,
            cfg_store.data.taskbar.mode == "normal",
        );
    }
    if cfg_store.data.night_shift.enabled && !is_test_run {
        set_night_shift(true, cfg_store.data.night_shift.warmth);
        if let Some(ref g) = guard {
            g.set_gamma_dirty(true);
        }
    }
    if cfg_store.data.osd.replace_native && !is_test_run {
        suppress_win10_native_osd(true);
    }
    configure_hotkeys(cfg_store.data.osd.replace_native, &cfg_store.data.keys);
    // Apply the tray hook preference before the worker starts polling tray items.
    macdesk_win32::trayhook::set_enabled(cfg_store.data.tray.hook_enabled);

    // 7. Start zero-polling OS-event-driven background runtime + dedicated WH_KEYBOARD_LL thread
    let bg = BackgroundRuntime::start(
        menubar.win.hwnd_isize(),
        WM_APP_WAKE,
        menubar.win.dpi_scale,
        &cfg_store,
        logger.clone(),
    );
    let mut subtitle_api = crate::subtitle_api::SubtitleApiRuntime::new(
        cfg_store.data_dir().to_path_buf(),
        menubar.win.hwnd_isize(),
        WM_APP_WAKE,
    );
    let win11_icon_kinds = || -> Vec<String> {
        vec![
            "explorer".into(),
            "downloads".into(),
            "trash_empty".into(),
            "trash_full".into(),
            "settings".into(),
        ]
    };
    let mut win11_icons_requested = false;
    if cfg_store.data.icon_style == "win11" {
        win11_icons_requested = true;
        bg.send(WorkerCommand::ExtractWin11Icons(win11_icon_kinds()));
    }
    // Shell discovery starts on first use. Only Launchpad requests decoded icons.
    if !cfg_store.data.tray.pinned_apps.is_empty() && !is_test_run {
        bg.send(WorkerCommand::LoadTray);
    }
    if cfg_store.is_first_launch && !is_test_run && !open_settings_on_start {
        popovers.toggle(ActivePopover::Onboarding);
    }
    for h in [
        menubar.win.hwnd_isize(),
        dock.win.hwnd_isize(),
        island.win.hwnd_isize(),
        popovers.win.hwnd_isize(),
        overlays.win.hwnd_isize(),
        stage_wall.win.hwnd_isize(),
        widget_gallery.win.hwnd_isize(),
        settings.win.hwnd_isize(),
    ] {
        bg.register_own_hwnd(h);
    }
    let mut refresh_secondary_docks = true;
    let mut applied_secondary_taskbar_hidden = None;
    let mut has_secondary_display = false;
    let mut previous_widgets_on_secondary = false;
    let mut secondary_enabled = false;
    let mut secondary_menubar_enabled = false;
    let mut previous_dock_config = cfg_store.data.dock.clone();
    let mut secondary_config = previous_dock_config.for_secondary();

    let (hk_tx, hk_rx) = unbounded::<HotkeyEvent>();
    if !is_test_run {
        spawn_keyboard_hook_thread(hk_tx);
    }
    // Issue #19: window activation now runs off the UI thread, so the UIPI-blocked notice has to
    // come back to the main loop instead of being opened from the worker.
    let (focus_blocked_tx, focus_blocked_rx) = unbounded::<()>();

    let mut wallpaper_page_visible = false;
    let mut catalog_page_visible = false;
    let mut catalog_textures = HashSet::<String>::new();
    let open_settings = |settings: &mut SettingsView, tab: usize| {
        logger.debug("ui", format!("打开/置顶偏好设置 (tab={tab})"));
        settings.open_tab(tab);
        bg.send(WorkerCommand::LoadLogs);
    };
    if open_settings_on_start {
        open_settings(&mut settings, 0);
    }
    // Restore a previously enabled local live wallpaper (video / GIF) on startup.
    if cfg_store.data.live_wallpaper.enabled {
        let path = cfg_store.data.live_wallpaper.active_file.clone();
        let fit = cfg_store.data.live_wallpaper.fit.clone();
        if !path.is_empty() && std::path::Path::new(&path).is_file() {
            logger.info("wallpaper", format!("启动时恢复动态壁纸: {path}"));
            std::thread::spawn(move || {
                let _ = macdesk_win32::live_wallpaper::apply_live_wallpaper(&path, &fit);
            });
        } else {
            cfg_store.data.live_wallpaper.enabled = false;
            queue_save_cfg(&bg, &cfg_store);
        }
    }

    // 8. Main 180Hz DWM-Synced / 0Hz Idle-Sleeping Event & Render Loop
    let mut snap = AppSnapshot::default();
    snap.log_file_path = logger.log_file().to_string_lossy().to_string();
    snap.hibernate_available = macdesk_win32::windows::hibernate_available();
    let mut actions: Vec<AppAction> = Vec::with_capacity(16);
    // QA hooks for isolated `--smoke-test` instances only: render a panel without driving the mouse.
    let qa_panel = is_test_run.then(|| std::env::var("MACDESK_QA_PANEL").unwrap_or_default());
    let qa_dock_preview_hwnd: Option<isize> = if is_test_run {
        std::env::var("MACDESK_QA_DOCK_PREVIEW_HWND")
            .ok()
            .and_then(|s| s.parse().ok())
    } else {
        None
    };
    let mut qa_dock_preview_done = false;
    if let Some(panel) = qa_panel.as_deref() {
        match panel {
            "controlcenter" => actions.push(AppAction::ToggleControlCenter(0.0)),
            "powermenu" => {
                // Hibernation is off on most desktops; force the tile so the 5-tile layout is checked.
                snap.hibernate_available = true;
                actions.push(AppAction::TogglePowerMenu { centered: true });
            }
            "launchpad" => {
                // Use only the test profile's catalog. Enter must never start a real application.
                append_launchpad_apps(&mut snap.catalog, &cfg_store.data.launchpad.custom_apps);
                overlays.open(ActiveOverlay::Launchpad);
            }
            "shortcuts" => settings.open_tab(7),
            kind @ ("todo" | "countdown") => {
                if let Some(item) = cfg_store.data.widgets.items.iter().find(|w| w.kind == kind) {
                    overlays.open_widget_editor(item);
                }
            }
            "updates" => settings.open_tab(8),
            "stage" => settings.open_tab(6),
            "compat" => {
                settings.open_tab(10);
            }
            _ => {}
        }
    }
    let mut last_frame = Instant::now();
    let init_dt = chrono::Local::now();
    let mut clock_anchor_instant = Instant::now();
    let mut clock_anchor_unix_ms = init_dt.timestamp_millis();
    let mut last_clock_sec = init_dt.timestamp();
    let mut last_clock_poll = Instant::now();
    let mut last_mid_cursor_at = Instant::now() - Duration::from_secs(1);
    let mut last_edge_cursor_at = Instant::now() - Duration::from_secs(1);
    let mut last_non_anim_commit_at = Instant::now() - Duration::from_secs(1);
    let mut last_warp_anim_at = Instant::now() - Duration::from_secs(1);
    let mut last_display_metrics = (screen_w, screen_h, (init_dpi * 100.0).round() as i32);
    let mut last_cursor_in_mid = false;
    let mut last_corner_trigger = Instant::now() - Duration::from_secs(5);
    let mut hot_corner_dwell: Option<(&'static str, Instant, bool)> = None;
    let mut keep_awake = false;
    let mut temp_taskbar_visible = false;
    // Issue #17: revealing the native tray also lifts the hidden taskbar. Track whether that lift
    // came from the tray action (so we can give it back) and whether the flyout ever appeared.
    let mut temp_taskbar_for_tray = false;
    let mut native_tray_seen = false;
    let mut last_tray_probe = Instant::now() - Duration::from_secs(1);
    // Issue #19: Win+D raises the shell's wallpaper host above HWND_BOTTOM widgets and never
    // notifies them (WS_EX_NOACTIVATE), so poll the Z-order and re-anchor the desktop layer.
    // After Win+D we enter a short burst window with a tighter probe interval because the shell
    // moves its host over several frames.
    let mut last_widget_anchor_probe = Instant::now() - Duration::from_secs(1);
    // Throttle for "widget refuses the desktop layer" diagnostics: a widget that never settles
    // would otherwise log twice a second forever.
    let mut last_widget_layer_log = Instant::now() - Duration::from_secs(10);
    // 帧看门狗：记录真实帧间隔。单帧 >200ms 直接 WARN（带上下文），并每 30s 汇总一次，
    // 这样"卡死几秒"能在日志里留下现场，而不是只能靠用户描述。
    let mut watchdog_last_report = Instant::now();
    let mut watchdog_frames: u32 = 0;
    let mut watchdog_slow: u32 = 0;
    let mut watchdog_max_ms: f32 = 0.0;
    // 空闲不睡（一直 60fps）时，用它记录"到底是哪个视图在动"，写进 30s 汇总。
    let mut anim_menubar = false;
    let mut anim_dock = false;
    let mut anim_island = false;
    // 桌面层 reconcile 连续失败时降频：失败的窗口每轮都会重来一遍 SetWindowPos + 校验，
    // 维持 120ms 的频率等于把主循环持续拖慢。
    let mut widget_layer_fail_streak: u32 = 0;
    let mut widget_anchor_burst_until: Option<Instant> = None;
    // Hook writes a burst timestamp directly at the Win+D keypress (channel events can be
    // coalesced/delayed); track the rising/falling edge so the tight probe ends cleanly.
    let mut was_in_anchor_burst = false;
    let mut pre_compat_taskbar_visible = false;
    let mut session_locked = false;
    let mut prev_mouse_down = false;
    // Real presented-frame telemetry over a 1s wall-clock window. Idle time is included,
    // so a stopped animation truthfully reads 0 FPS instead of keeping a stale 180.
    let mut displayed_fps = 0.0f32;
    let mut fps_window_started = Instant::now();
    let mut fps_window_frames: u32 = 0;
    let mut skip_next_fps_frame = false;
    // The check → offer → download → install flow. It owns the update status; the
    // snapshot only ever holds a copy of it (see `updater_flow.rs`).
    let mut update_flow = UpdateFlow::new();
    let allow_auto_check = !is_test_run && !desktop_test;
    let mut auto_check = allow_auto_check && cfg_store.data.updates.auto_check;
    if auto_check && let Some(saved) = &cfg_store.data.updates.reminder {
        update_flow.restore_reminder(saved, Instant::now(), chrono::Utc::now().timestamp_millis());
    }
    snap.update = update_flow.status().clone();
    // QA hook: render the upgrade popup without a real newer release (MACDESK_FAKE_UPDATE=1).
    if is_test_run && std::env::var("MACDESK_FAKE_UPDATE").is_ok_and(|v| v == "1") {
        logger.info("updater", "QA: 注入假更新并弹出升级提示");
        let fake = UpdateStatus {
            has_update: true,
            latest_version: "9.9.9".into(),
            asset_name: "MacDesk-9.9.9-x64-Portable.zip".into(),
            asset_url: "https://example.invalid/MacDesk-9.9.9-x64-Portable.zip".into(),
            asset_sha256: Some([0; 32]),
            release_notes: "· 副屏 Dock 唤醒已开应用时，窗口跟随到程序坞所在屏\n· 桌面时钟宽幅/大号尺寸的秒数自动刷新\n· 托盘隐藏溢出区的展开与收起更稳定".into(),
            ..update_flow.status().clone()
        };
        run_update_effects(
            update_flow.checked(fake, true),
            &mut update_flow,
            &bg,
            &logger,
            &mut overlays,
            &mut cfg_store,
        );
        snap.update = update_flow.status().clone();
    }
    let mut end_session_restored = false;
    let mut was_heavy_open = false;
    let mut prev_stage_open = false;
    let mut last_stage_stats_paint = Instant::now() - Duration::from_secs(10);
    let mut trim_pending = true;
    let mut last_trim_at = None;
    let mut reclaim_pending = low_memory;
    let mut last_memory_reclaim_at: Option<Instant> = None;
    let mut last_memory_activity = Instant::now();
    let mut last_ui_activity = Instant::now();
    let mut backdrop_due_at = None;
    let mut last_wa_check = Instant::now();
    let mut work_area_recheck_at: Option<Instant> = None;
    let mut refit_after_recheck = false;
    let mut last_obstruction_refit: Option<(isize, Instant)> = None;
    let mut post_boot_wa_done = false;
    let mut first_cursor_sync = true;
    let mut prev_any_animating = false;
    let mut woke_from_sleep = true;
    let mut monitor_refreshes: Vec<MonitorTarget> = monitor_modes()
        .into_iter()
        .map(MonitorTarget::from_mode)
        .collect();
    let mut monitor_cadences = vec![MonitorCadence::default(); monitor_refreshes.len()];
    let mut last_monitor_refresh_probe = Instant::now();
    if !monitor_refreshes.is_empty() {
        logger.info(
            "display",
            format!("各屏刷新率: {}", format_monitor_refreshes(&monitor_refreshes)),
        );
    }
    let mut smoke_baseline: Option<(Instant, ProcessTelemetry)> = None;
    let mut bench_done = false;
    let mut preview_uploads = 0u64;
    let mut preview_upload_us = 0u64;
    let mut preview_discarded = 0u64;
    let mut has_preview_textures = false;
    let mut stage_preview_monitors = 0;
    let mut lyrics_lookup_in_flight = None;
    // Track generation for which the undecided-app prompt was already surfaced, so
    // switching tabs or collapsing the island is not undone every frame.
    let mut lyrics_consent_offered: Option<u64> = None;
    let mut media_track_generation = 0u64;
    let mut last_played: Option<(String, String)> = None;
    let mut cover_generation = 0u64;
    let mut cover_requested = None;
    let mut cover_busy = false;
    let mut connected_headsets: Option<Vec<(String, String)>> = None;
    let mut last_output = String::new();
    let boot_at = Instant::now();
    let mut update_checks = CheckSchedule::new(boot_at);
    let mut vol_override_until: Option<Instant> = None;
    let mut bri_override_until: Option<Instant> = None;
    let mut last_os_env_refresh: Option<Instant> = None;
    let mut last_pinned_tray_sync = Instant::now();
    let mut last_trayhook_poll: Option<Instant> = None;
    let mut last_trayhook_sig: u64 = 0;
    let mut window_badges = wechat::Badges::default();
    let mut tray_badges = wechat::Badges::default();
    let mut last_left_tray_click: Option<(String, Instant)> = None;
    let mut devices_refresh_due: Option<Instant> = None;
    let mut devices_refresh_followup: Option<Instant> = None;
    let mut last_wake_peripheral_refresh: Option<Instant> = None;
    let mut alerted_low_battery: HashSet<String> = HashSet::new();
    let sync_pinned_gpu_keys = |gpu: &mut GpuDevice,
                                cfg: &macdesk_core::config::MacDeskConfig,
                                snap: &AppSnapshot| {
        let mut keys: Vec<String> = cfg.pins.iter().map(|p| p.path.clone()).collect();
        if !cfg.tray.pinned_apps.is_empty() {
            for item in &snap.tray_items {
                if cfg.tray.is_pinned(&item.pin_key()) {
                    if !item.icon_key.is_empty() {
                        keys.push(item.icon_key.clone());
                    }
                    if !item.exe_path.is_empty() {
                        keys.push(item.exe_path.clone());
                    }
                }
            }
        }
        gpu.set_pinned_icon_keys(&keys);
    };
    let mut last_appbar_sig = (
        cfg_store.data.menubar.enabled,
        cfg_store.data.menubar.reserve,
        cfg_store.data.menubar.hide_mode.clone(),
        cfg_store.data.dock.enabled,
        cfg_store.data.dock.reserve,
        cfg_store.data.dock.hide_mode.clone(),
        cfg_store.data.dock.icon_size.round() as i32,
        cfg_store.data.dock.bottom_offset.round() as i32,
        cfg_store.data.taskbar.mode.clone(),
    );
    menubar.sync_hide_target(&cfg_store.data, &snap, false);
    let mut last_osd_replace = cfg_store.data.osd.replace_native;
    let mut last_keys_cfg = cfg_store.data.keys.clone();
    let mut app_vol_overrides: HashMap<String, (u8, bool, Instant)> = HashMap::new();
    let mut audio_dev_override: Option<(String, String, Instant)> = None;
    let mut local_cleared_notif_id: i64 = 0;
    let mut local_dismissed_notifs: HashSet<i64> = HashSet::new();
    let mut latest_local_ai_providers: Vec<AiProviderQuota> = Vec::new();
    let mut latest_relay_providers: Vec<AiProviderQuota> = Vec::new();
    // Warm the Launchpad catalog and its first two icon pages after the boot burst settles.
    // Icons land only in the compressed packed cache; no GPU textures are uploaded until
    // Launchpad is actually opened.
    let launchpad_prewarm_enabled = !is_test_run
        || std::env::var("MACDESK_QA_PREWARM").ok().as_deref() == Some("1");
    let mut launchpad_prewarm_at =
        launchpad_prewarm_enabled.then(|| Instant::now() + Duration::from_millis(1500));
    let mut launchpad_prewarm_icons_pending = false;
    let mut dock_live_previews: HashSet<isize> = HashSet::new();
    let mut dock_live_attempted: HashSet<isize> = HashSet::new();
    let mut stage_hidden_live: HashMap<isize, StageHiddenLiveState> = HashMap::new();
    'main: loop {
        // 帧看门狗用的迭代起点：只统计"这一轮主循环真正干活的时间"，不包含后面的休眠。
        let iter_t0 = Instant::now();
        // Refresh rates can change without resolution/DPI changing (60 ↔ 160 Hz), so probe
        // cheaply every couple of seconds and keep each physical display's own value.
        if last_monitor_refresh_probe.elapsed() >= Duration::from_secs(2) {
            last_monitor_refresh_probe = Instant::now();
            let fresh: Vec<MonitorTarget> = monitor_modes()
                .into_iter()
                .map(MonitorTarget::from_mode)
                .collect();
            if !fresh.is_empty() && fresh != monitor_refreshes {
                let old_monitors = std::mem::replace(&mut monitor_refreshes, fresh);
                let next_cadences = monitor_refreshes
                    .iter()
                    .map(|monitor| {
                        old_monitors
                            .iter()
                            .position(|old| old.device == monitor.device)
                            .and_then(|index| monitor_cadences.get(index).cloned())
                            .unwrap_or_default()
                    })
                    .collect();
                monitor_cadences = next_cadences;
                logger.debug(
                    "display",
                    format!("各屏刷新率更新: {}", format_monitor_refreshes(&monitor_refreshes)),
                );
            }
        }
        if !is_test_run {
            if cfg_store.data.subtitle_api.enabled
                && cfg_store.data.subtitle_api.token.trim().is_empty()
            {
                match crate::subtitle_api::generate_token() {
                    Some(token) => {
                        cfg_store.data.subtitle_api.token = token;
                        queue_save_cfg(&bg, &cfg_store);
                    }
                    None => logger.warn("subtitle-api", "系统随机源不可用，无法生成字幕接口令牌"),
                }
            }
            subtitle_api.sync(&cfg_store.data.subtitle_api, &logger);
        }
        // Pump all pending Win32 messages without blocking
        unsafe {
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, None, 0, 0, PM_REMOVE).as_bool() {
                if msg.message == WM_QUIT {
                    break 'main;
                }
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        // 阶段计时：消息泵（含第三方窗口回调，可能被挂起的应用拖住）
        let t_pump_ms = iter_t0.elapsed().as_secs_f32() * 1000.0;
        if stage_wall.open || !secondary_stage_walls.is_empty() {
            sync_stage_transfer_targets(&mut stage_wall, &mut secondary_stage_walls);
        }

        if settings_request.take()? {
            // Apply the request before draining window events. A close or minimize in
            // the same frame must win over the last request in a burst of launches.
            if settings.open {
                settings.open_tab(settings.active_tab);
            } else {
                // A relaunch should land on the page the user was last on, not page 1.
                let tab = settings.active_tab;
                open_settings(&mut settings, tab);
            }
        }

        // Drain granular OS-event-driven background updates (zero monolithic AppSnapshot cloning!)
        bg.ack_ui_wake();
        for event in subtitle_api.drain() {
            match event {
                crate::subtitle_api::SubtitleApiEvent::Show {
                    text,
                    translation,
                    source,
                    ttl_ms,
                    sequence,
                } => {
                    logger.debug(
                        "subtitle-api",
                        format!("收到外部字幕 #{sequence}（{} 字符）", text.chars().count()),
                    );
                    island.show_external_subtitle(text, translation, source, ttl_ms);
                    island.measure_external_subtitle(&gpu);
                }
                crate::subtitle_api::SubtitleApiEvent::Clear => {
                    island.clear_external_subtitle();
                }
            }
        }
        let mut had_bg_event = false;
        while let Ok(ev) = bg.event_rx.try_recv() {
            had_bg_event = true;
            match ev {
                WorkerEvent::WindowsUpdated(scan) => {
                    let s = *scan;
                    let next_fs = s.fullscreen_active;
                    let fs_changed = next_fs != snap.fullscreen_active;
                    let newly_obstructed = s.foreground_overlaps_menubar
                        && (!snap.foreground_overlaps_menubar || s.active_hwnd != snap.active_hwnd);
                    if !is_test_run && newly_obstructed && !next_fs
                        && last_obstruction_refit.is_none_or(|(hwnd, when)| {
                            hwnd != s.active_hwnd || when.elapsed() >= Duration::from_secs(2)
                        })
                    {
                        last_obstruction_refit = Some((s.active_hwnd, Instant::now()));
                        work_area_recheck_at.get_or_insert(Instant::now() + Duration::from_millis(120));
                        refit_after_recheck = true;
                    }
                    if !is_test_run && fs_changed && !next_fs {
                        work_area_recheck_at.get_or_insert(Instant::now() + Duration::from_millis(120));
                    }
                    let mb_changed = s.active_app_name != snap.active_app_name
                        || s.foreground_overlaps_menubar != snap.foreground_overlaps_menubar
                        || fs_changed
                        || s.primary_has_maximized != snap.primary_has_maximized;
                    let dock_changed = s.active_hwnd != snap.active_hwnd
                        || fs_changed
                        || s.primary_has_maximized != snap.primary_has_maximized
                        || s.dock_overlapped != snap.dock_overlapped
                        || s.windows.len() != snap.windows.len()
                        || s.windows
                            .iter()
                            .zip(snap.windows.iter())
                            .any(|(a, b)| {
                                a.hwnd != b.hwnd || a.minimized != b.minimized || a.is_active != b.is_active
                                    || a.title != b.title || a.app_name != b.app_name || a.exe_path != b.exe_path
                            });
                    let stage_windows_changed = stage_any_open(&stage_wall, &secondary_stage_walls) && {
                        if s.windows.len() != snap.windows.len() {
                            true
                        } else {
                            // Ignore pure EnumWindows Z-order permutations when switching focus
                            // between mounted real windows! Repaint only if set/titles/minimized changed.
                            s.windows.iter().any(|nw| {
                                match snap.windows.iter().find(|ow| ow.hwnd == nw.hwnd) {
                                    Some(ow) => {
                                        ow.title != nw.title
                                            || ow.app_name != nw.app_name
                                            || ow.minimized != nw.minimized
                                            || ow.rect != nw.rect
                                    }
                                    None => true,
                                }
                            })
                        }
                    };
                    let island_changed = fs_changed
                        || s.primary_has_maximized != snap.primary_has_maximized
                        || s.foreground_overlaps_menubar != snap.foreground_overlaps_menubar;

                    // Shell controls belong to the previous app, even when accessibility
                    // tools temporarily activate a no-activate surface to click it.
                    let shell_control_focused = [
                        popovers.win.hwnd_isize(), menubar.win.hwnd_isize(),
                        dock.win.hwnd_isize(), island.win.hwnd_isize(),
                    ].contains(&s.active_hwnd);
                    if !shell_control_focused {
                        snap.active_hwnd = s.active_hwnd;
                        snap.active_exe_path = s.active_exe_path;
                        snap.active_class = s.active_class;
                        snap.active_app_name = s.active_app_name;
                        snap.active_window_title = s.active_window_title;
                    }
                    snap.fullscreen_active = next_fs;
                    snap.primary_has_maximized = s.primary_has_maximized;
                    snap.foreground_overlaps_menubar = s.foreground_overlaps_menubar;
                    snap.dock_overlapped = s.dock_overlapped;
                    // A window may minimize while its preview is already open.
                    if cfg_store.data.dock.minimized_preview {
                        if let ActivePopover::DockPreview { hwnds, .. } = &popovers.active {
                            for &(hwnd, _, _) in hwnds.iter().take(5) {
                                let minimized = s.windows.iter().any(|w| w.hwnd == hwnd && w.minimized);
                                let was_minimized = snap.windows.iter().any(|w| w.hwnd == hwnd && w.minimized);
                                if was_minimized && !minimized {
                                    gpu.forget_window_preview(hwnd);
                                }
                                if minimized && !was_minimized {
                                    bg.send(WorkerCommand::RequestWindowPreview(hwnd));
                                }
                                popovers.dirty |= minimized != was_minimized;
                            }
                        }
                    }
                    snap.windows = s.windows;
                    if let Some(pid) = window_badges.update(
                        snap.windows.iter().map(|w| (w.pid, w.hwnd, w.exe_path.as_str(), w.title.as_str()))
                    ) {
                        if !session_locked && !stage_any_open(&stage_wall, &secondary_stage_walls)
                            && !macdesk_win32::windows::is_process_foreground(pid)
                        {
                            island.wechat_flash(pid, &cfg_store.data, &snap);
                        }
                    }

                    if fs_changed {
                        logger.info("window-state", format!("全屏避让{}: {} (顶栏模式={})",
                            if next_fs { "启用" } else { "退出" }, snap.active_app_name,
                            cfg_store.data.menubar.hide_mode));
                        bg.set_fullscreen_active(next_fs || snap.native_compatibility);
                        set_fullscreen_bypass(session_locked || next_fs);
                        first_cursor_sync |= !next_fs;
                        if !is_test_run {
                            raw_mouse::reconcile(menubar.win.hwnd(), session_locked, &snap, &stage_wall);
                        }
                        if cfg_store.data.widgets.enabled || widgets.any_visible() {
                            widgets.dirty = true;
                        }
                    }

                    dock.sync_hide_target(&cfg_store.data, &cfg_store.data.dock, &snap);
                    for secondary in &mut secondary_docks {
                        secondary.sync_hide_target(&cfg_store.data, &secondary_config, &snap);
                    }
                    menubar.sync_hide_target(&cfg_store.data, &snap, popovers.is_top_popover_open() && popovers.dock_monitor().is_none());
                    for bar in &mut secondary_menubars {
                        bar.sync_hide_target(&cfg_store.data, &snap, popovers.is_top_popover_open() && popovers.dock_monitor() == bar.monitor_rect());
                    }
                    if next_fs && matches!(popovers.active, ActivePopover::DockPreview { .. }) {
                        popovers.close();
                    }

                    if mb_changed {
                        menubar.dirty = true;
                    }
                    if dock_changed {
                        mark_docks_dirty(&mut dock, &mut secondary_docks);
                    }
                    if island_changed {
                        island.mark_state_dirty();
                    }
                    if stage_windows_changed {
                        mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    }
                    if matches!(overlays.active, ActiveOverlay::Switcher { .. }) {
                        overlays.dirty = true;
                    }
                }
                WorkerEvent::WindowDragEnded => {
                    if stage_any_open(&stage_wall, &secondary_stage_walls) {
                        mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    }
                }
                WorkerEvent::StatsUpdated(mut next) => {
                    let now_s = Instant::now();
                    let dragging_cc = matches!(popovers.active, ActivePopover::ControlCenter { .. })
                        && popovers.is_dragging();
                    if dragging_cc || bri_override_until.is_some_and(|t| now_s < t) {
                        next.brightness = snap.stats.brightness;
                    }
                    // Compare FORMATTED text so 1 B/s background TCP noise NEVER triggers full repaints!
                    let net_text_changed = format_net_speed_short(next.net_rx_bps)
                        != format_net_speed_short(snap.stats.net_rx_bps);
                    let cpu_ram_bat_changed = next.cpu_pct != snap.stats.cpu_pct
                        || next.ram_pct != snap.stats.ram_pct
                        || next.battery_pct != snap.stats.battery_pct
                        || next.battery_charging != snap.stats.battery_charging;
                    let mb_changed = cpu_ram_bat_changed
                        || ((cfg_store.data.menubar.show_net_speed
                            || (cfg_store.data.menubar.secondary.enabled && cfg_store.data.menubar.secondary.show_net_speed)) && net_text_changed);
                    let dock_changed = next.recycle_count != snap.stats.recycle_count;
                    dock.on_meter_sample(&cfg_store.data.dock, &snap.stats, &next);
                    for secondary in &mut secondary_docks {
                        secondary.on_meter_sample(&secondary_config, &snap.stats, &next);
                    }
                    let has_stats_widget = if cfg_store.data.widgets.items.is_empty() {
                        cfg_store.data.widgets.stats
                    } else {
                        cfg_store.data.widgets.items.iter().any(|w| w.kind == "stats")
                    };
                    let widgets_changed = cfg_store.data.widgets.enabled
                        && has_stats_widget
                        && (next.cpu_pct != snap.stats.cpu_pct
                            || next.ram_pct != snap.stats.ram_pct
                            || net_text_changed);
                    let cc_changed = next.brightness != snap.stats.brightness;
                    let bat_changed = next.battery_pct != snap.stats.battery_pct
                        || next.battery_charging != snap.stats.battery_charging
                        || next.has_battery != snap.stats.has_battery;
                    let stage_cpu_ram_changed = (next.cpu_pct.abs_diff(snap.stats.cpu_pct) >= 5
                        || (next.ram_used_gb - snap.stats.ram_used_gb).abs() >= 0.5)
                        && last_stage_stats_paint.elapsed() >= Duration::from_secs(4);
                    let mem_changed = (next.process_mem_mb - snap.stats.process_mem_mb).abs() >= 0.5;

                    snap.stats = next;
                    if mb_changed {
                        menubar.dirty = true;
                    }
                    if dock_changed {
                        mark_docks_dirty(&mut dock, &mut secondary_docks);
                    }
                    if widgets_changed {
                        widgets.mark_kind_dirty("stats");
                    }
                    if bat_changed && cfg_store.data.widgets.enabled {
                        widgets.mark_kind_dirty("battery");
                    }
                    if cc_changed && matches!(popovers.active, ActivePopover::ControlCenter { .. }) {
                        popovers.dirty = true;
                    }
                    if bat_changed && matches!(popovers.active, ActivePopover::Battery { .. }) {
                        popovers.dirty = true;
                    }
                    if stage_any_open(&stage_wall, &secondary_stage_walls) && stage_cpu_ram_changed {
                        last_stage_stats_paint = Instant::now();
                        mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    }
                    if settings.open && !settings.minimized && settings.active_tab == 8 && mem_changed {
                        settings.dirty = true;
                    }
                }
                WorkerEvent::OutputChanged(id, name) => {
                    if id != last_output && !id.is_empty() && !name.is_empty() {
                        last_output = id;
                        if !session_locked && !snap.shell_suspended() && cfg_store.data.island.enabled {
                            island.show_output(&name);
                        }
                    }
                }
                WorkerEvent::CoverReady(id, pixels) => {
                    cover_busy = false;
                    if id == cover_generation {
                        island.set_cover(pixels);
                    }
                }
                WorkerEvent::PeripheralsUpdated(devs, headphones) => {
                    if let Some(previous) = &connected_headsets {
                        if !session_locked && !snap.shell_suspended() && cfg_store.data.island.enabled {
                            for (id, name) in &headphones {
                                if !previous.iter().any(|(old, _)| old == id) {
                                    let charge = devs.iter().find(|d| d.id == *id).map(|d| d.percent);
                                    island.show_headphones(name, charge);
                                }
                            }
                        }
                    }
                    connected_headsets = Some(headphones);
                    // Clear alert memory once a device disconnects or recharges above 25%
                    let still_low_or_cool: HashSet<String> = devs
                        .iter()
                        .filter(|d| d.connected && d.percent <= 25 && !d.charging)
                        .map(|d| d.id.clone())
                        .collect();
                    alerted_low_battery.retain(|id| still_low_or_cool.contains(id));

                    if cfg_store.data.menubar.low_battery_alert
                        && !is_test_run
                        && !snap.shell_suspended()
                        && !session_locked
                    {
                        if let Some(low_dev) = devs.iter().find(|d| {
                            d.connected
                                && !d.charging
                                && d.percent <= 15
                                && !alerted_low_battery.contains(&d.id)
                        }) {
                            alerted_low_battery.insert(low_dev.id.clone());
                            island.trigger_low_battery_alert(&low_dev.name, low_dev.percent);
                        }
                    }

                    snap.peripherals = devs;
                    menubar.dirty = true;
                    if cfg_store.data.widgets.enabled {
                        widgets.mark_kind_dirty("battery");
                    }
                    if matches!(popovers.active, ActivePopover::Battery { .. }) {
                        popovers.dirty = true;
                    }
                    if widget_gallery.open {
                        widget_gallery.dirty = true;
                    }
                }
                WorkerEvent::AudioUpdated(new_audio) => {
                    let mut a = *new_audio;
                    let now_s = Instant::now();
                    let dragging_cc = matches!(popovers.active, ActivePopover::ControlCenter { .. })
                        && popovers.is_dragging();
                    if dragging_cc || vol_override_until.is_some_and(|t| now_s < t) {
                        a.volume = snap.audio.volume;
                        a.muted = snap.audio.muted;
                    }
                    app_vol_overrides.retain(|_, (_, _, until)| now_s < *until);
                    for sess in &mut a.sessions {
                        if let Some(&(ov_vol, ov_muted, _)) = app_vol_overrides.get(&sess.key) {
                            sess.volume = ov_vol;
                            sess.muted = ov_muted;
                        }
                    }
                    if let Some((ref ov_id, ref ov_name, until)) = audio_dev_override {
                        if now_s < until {
                            a.default_id = ov_id.clone();
                            if !ov_name.is_empty() {
                                a.device_name = ov_name.clone();
                            }
                            for d in &mut a.devices {
                                d.is_default = d.id == *ov_id;
                            }
                        } else {
                            audio_dev_override = None;
                        }
                    }
                    snap.audio = a;
                    if matches!(popovers.active, ActivePopover::ControlCenter { .. }) {
                        popovers.dirty = true;
                    }
                }
                WorkerEvent::SeekCompleted(track, accepted) => {
                    if track == media_track(&snap.media) {
                        if !accepted { logger.debug("media", "播放器拒绝跳转，保持实际播放进度"); }
                        island.mark_state_dirty();
                    }
                }
                WorkerEvent::MediaUpdated(m) => {
                    let m = *m;
                    let track_changed = m.title != snap.media.title || m.artist != snap.media.artist
                        || m.app_name != snap.media.app_name;
                    let more_precise = !snap.media.has_lyrics_duration() && m.has_lyrics_duration();
                    if track_changed || more_precise {
                        media_track_generation = media_track_generation.wrapping_add(1);
                    }
                    if more_precise {
                        island.cancel_lyrics_lookup();
                    }
                    let summary_changed = track_changed || m.active != snap.media.active
                        || m.playing != snap.media.playing;
                    if track_changed {
                        cover_generation = cover_generation.wrapping_add(1);
                        gpu.forget_bitmap("island:previous");
                        gpu.forget_bitmap("island:cover");
                        if m.title != snap.media.title || m.app_name != snap.media.app_name {
                            island.clear_track_banner();
                        }
                    }
                    // SMTC can publish an empty or paused track between two songs.
                    if m.active && m.playing && !m.title.trim().is_empty()
                        && !last_played.as_ref().is_some_and(|(app, title)| app == &m.app_name && title == &m.title)
                    {
                        if last_played.is_some() && !session_locked && !snap.shell_suspended()
                            && cfg_store.data.island.enabled && cfg_store.data.island.modules.media.enabled
                            && cfg_store.data.island.modules.media.display == "compact"
                        {
                            island.show_track(&m.title);
                        }
                        last_played = Some((m.app_name.clone(), m.title.clone()));
                    }
                    snap.media = m;
                    island.media_updated(track_changed, summary_changed);
                    if summary_changed {
                        let has_media_widget = if cfg_store.data.widgets.items.is_empty() {
                            cfg_store.data.widgets.media
                        } else {
                            cfg_store.data.widgets.items.iter().any(|w| w.kind == "media")
                        };
                        if cfg_store.data.widgets.enabled && has_media_widget {
                            widgets.mark_kind_dirty("media");
                        }
                    }
                }
                WorkerEvent::MediaLyricsLoaded { track, result } => {
                    if track == media_track(&snap.media) {
                        match result {
                            Ok(lyrics) => {
                                island.set_lyrics(lyrics);
                                island.expanded = true;
                                island.active_tab = "media".into();
                            }
                            Err(error) => overlays.open(ActiveOverlay::Notice {
                                title: "无法导入歌词".into(),
                                subtitle: error,
                                expires_at: Instant::now() + Duration::from_secs(4),
                            }),
                        }
                    }
                }
                WorkerEvent::MediaLyricsMatched(lyrics) => {
                    if lyrics_lookup_in_flight.take() == Some(media_track_generation)
                        && cfg_store.data.island.auto_lyrics
                        && cfg_store.data.island.lyrics_online_decision(&snap.media.app_name)
                            == LyricsOnlineDecision::Allowed
                    {
                        logger.debug("media", if lyrics.is_some() { "已自动匹配同步歌词" } else { "未匹配到同步歌词" });
                        island.complete_lyrics_lookup(lyrics);
                    }
                }
                WorkerEvent::PrivacyUpdated { mic, cam } => {
                    if snap.mic_in_use != mic || snap.cam_in_use != cam {
                        snap.mic_in_use = mic;
                        snap.cam_in_use = cam;
                        island.mark_state_dirty();
                    }
                }
                WorkerEvent::WechatFlash(pid) => {
                    if !session_locked && !stage_any_open(&stage_wall, &secondary_stage_walls) {
                        island.wechat_flash(pid, &cfg_store.data, &snap);
                    }
                }
                WorkerEvent::NotificationsUpdated(mut list) => {
                    if local_cleared_notif_id > 0 || !local_dismissed_notifs.is_empty() {
                        list.retain(|n| {
                            n.id > local_cleared_notif_id && !local_dismissed_notifs.contains(&n.id)
                        });
                    }
                    let count_changed = list.len() != snap.notifications.len();
                    snap.notifications = list;
                    if count_changed {
                        menubar.dirty = true;
                        island.mark_state_dirty();
                    }
                    if matches!(popovers.active, ActivePopover::Notifications { .. }) {
                        popovers.dirty = true;
                    }
                }
                WorkerEvent::AiQuotaUpdated(ai) => {
                    if settings.open && matches!(settings.active_tab, 6 | 11) { settings.dirty = true; }
                    latest_local_ai_providers = ai.all_providers;
                    let merged = merge_ai_quota_providers(
                        &cfg_store.data.ai_quota,
                        latest_local_ai_providers.clone(),
                        latest_relay_providers.clone(),
                    );
                    let changed = merged.compact_text != snap.ai_quota.compact_text
                        || merged.primary_is_low != snap.ai_quota.primary_is_low
                        || merged.providers.len() != snap.ai_quota.providers.len();
                    snap.ai_quota = merged;
                    // A "name only" top-bar label stays constant while quota values change.
                    // Refresh the data surfaces on each update independently of that label.
                    island.mark_state_dirty();
                    if cfg_store.data.widgets.enabled { widgets.mark_kind_dirty("ai_quota"); }
                    if changed {
                        menubar.dirty = true;
                        island.mark_state_dirty();
                        let has_ai_widget = if cfg_store.data.widgets.items.is_empty() {
                            cfg_store.data.widgets.ai_quota
                        } else {
                            cfg_store.data.widgets.items.iter().any(|w| w.kind == "ai_quota")
                        };
                        if cfg_store.data.widgets.enabled && has_ai_widget {
                            widgets.mark_kind_dirty("ai_quota");
                        }
                    }
                    if matches!(popovers.active, ActivePopover::AiQuota { .. }) {
                        popovers.dirty = true;
                    }
                    if stage_any_open(&stage_wall, &secondary_stage_walls) && changed {
                        mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    }
                }
                WorkerEvent::RelaysUpdated(relays) => {
                    if settings.open && matches!(settings.active_tab, 6 | 11) { settings.dirty = true; }
                    latest_relay_providers = relays;
                    let merged = merge_ai_quota_providers(
                        &cfg_store.data.ai_quota,
                        latest_local_ai_providers.clone(),
                        latest_relay_providers.clone(),
                    );
                    let changed = merged.compact_text != snap.ai_quota.compact_text
                        || merged.primary_is_low != snap.ai_quota.primary_is_low
                        || merged.providers.len() != snap.ai_quota.providers.len();
                    snap.ai_quota = merged;
                    island.mark_state_dirty();
                    if cfg_store.data.widgets.enabled { widgets.mark_kind_dirty("ai_quota"); }
                    if changed {
                        menubar.dirty = true;
                        island.mark_state_dirty();
                        if cfg_store.data.widgets.enabled {
                            widgets.mark_kind_dirty("ai_quota");
                        }
                    }
                    if matches!(popovers.active, ActivePopover::AiQuota { .. }) {
                        popovers.dirty = true;
                    }
                    if stage_any_open(&stage_wall, &secondary_stage_walls) && changed {
                        mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    }
                }
                WorkerEvent::WeatherUpdated { key, weather } => {
                    snap.weather_by_city.insert(key, *weather);
                    if cfg_store.data.widgets.enabled {
                        widgets.mark_kind_dirty("weather");
                    }
                    if widget_gallery.open {
                        widget_gallery.dirty = true;
                    }
                }
                WorkerEvent::ProxyUpdated(p) => {
                    let p = *p;
                    let changed = p.active != snap.proxy.active || p.delay_ms != snap.proxy.delay_ms;
                    snap.proxy = p;
                    if changed {
                        menubar.dirty = true;
                        if stage_any_open(&stage_wall, &secondary_stage_walls) {
                            mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                        }
                    }
                }
                WorkerEvent::TrayActionUnavailable(title) => {
                    overlays.open(ActiveOverlay::Notice {
                        title: format!("请从 Windows 原生托盘操作{title}"),
                        subtitle: "可从程序坞右键菜单临时显示 Windows 任务栏，再操作原生托盘图标".into(),
                        expires_at: Instant::now() + Duration::from_millis(4800),
                    });
                }
                WorkerEvent::AppLaunchFailed { name, reason } => {
                    let summary = reason.split(':').next().unwrap_or(&reason);
                    overlays.open(ActiveOverlay::Notice {
                        title: format!("无法打开{name}"),
                        subtitle: format!("{summary}。详情见「设置 → 运行日志」"),
                        expires_at: Instant::now() + Duration::from_secs(8),
                    });
                }
                WorkerEvent::TrayUpdated(items) => {
                    snap.tray_items = items;
                    if let Some(pid) = tray_badges.update(
                        snap.tray_items.iter().map(|t| (t.pid, t.hwnd, t.exe_path.as_str(), t.tooltip.as_str()))
                    ) {
                        if !session_locked && !stage_any_open(&stage_wall, &secondary_stage_walls)
                            && !macdesk_win32::windows::is_process_foreground(pid)
                        {
                            island.wechat_flash(pid, &cfg_store.data, &snap);
                        }
                    }
                    if stage_any_open(&stage_wall, &secondary_stage_walls) {
                        mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    }
                    if !cfg_store.data.tray.pinned_apps.is_empty() {
                        sync_pinned_gpu_keys(&mut gpu, &cfg_store.data, &snap);
                        menubar.dirty = true;
                    }
                    if matches!(popovers.active, ActivePopover::Tray { .. }) {
                        popovers.dirty = true;
                    }
                }
                WorkerEvent::DownloadsUpdated(items) => {
                    let top_changed = items.first() != snap.downloads.first();
                    snap.downloads = items;
                    if matches!(popovers.active, ActivePopover::Downloads { .. }) {
                        popovers.dirty = true;
                    }
                    if stage_any_open(&stage_wall, &secondary_stage_walls) && top_changed {
                        mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    }
                }
                WorkerEvent::RecommendedPinsReady(recs) => {
                    // Upgrade legacy cmd.exe pin to Windows Terminal if wt.exe is present
                    if recs
                        .iter()
                        .any(|r| r.path.to_ascii_lowercase().ends_with("wt.exe"))
                    {
                        cfg_store
                            .data
                            .pins
                            .retain(|p| !p.path.to_ascii_lowercase().ends_with("\\cmd.exe"));
                    }
                    let mut extract_paths = Vec::new();
                    for rec in recs {
                        let exists = cfg_store.data.pins.iter().any(|p| {
                            p.path.eq_ignore_ascii_case(&rec.path)
                                || (!rec.name.is_empty() && p.name.eq_ignore_ascii_case(&rec.name))
                        });
                        if !exists {
                            extract_paths.push(rec.path.clone());
                            cfg_store.data.pins.push(rec);
                        }
                    }
                    if !extract_paths.is_empty() {
                        bg.send(WorkerCommand::ExtractIconsBatch(extract_paths));
                    }
                    let pin_keys: Vec<String> = cfg_store.data.pins.iter().map(|p| p.path.clone()).collect();
                    gpu.set_pinned_icon_keys(&pin_keys);
                    queue_save_cfg(&bg, &cfg_store);
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    mark_docks_dirty(&mut dock, &mut secondary_docks);
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                WorkerEvent::RelaysDiscovered(discovered) => {
                    let mut added = 0usize;
                    for item in discovered {
                        let exists = cfg_store.data.ai_quota.relays.iter().any(|r| {
                            macdesk_win32::ai_relay::normalize_relay_origin(&r.base_url)
                                .eq_ignore_ascii_case(&item.base_url)
                        });
                        if !exists {
                            cfg_store.data.ai_quota.relays.push(AiRelayConfig {
                                id: format!(
                                    "relay-{}-{}",
                                    chrono::Utc::now().timestamp_millis(),
                                    added
                                ),
                                ..item
                            });
                            added += 1;
                        }
                    }
                    if added > 0 {
                        queue_save_cfg(&bg, &cfg_store);
                        bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                        bg.send(WorkerCommand::RefreshRelays);
                        overlays.open(ActiveOverlay::Notice {
                            title: format!("已自动导入 {added} 个本机中转站配置"),
                            subtitle: "正在后台实时查询余额...".into(),
                            expires_at: Instant::now() + Duration::from_millis(2400),
                        });
                    } else {
                        overlays.open(ActiveOverlay::Notice {
                            title: "未发现新的远端 API 中转站环境变量".into(),
                            subtitle: "请点击「+ 添加中转站 / Key」手动粘贴域名和 API Key".into(),
                            expires_at: Instant::now() + Duration::from_millis(2600),
                        });
                    }
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                WorkerEvent::CatalogUpdated(_) if qa_panel.as_deref() == Some("launchpad") => {}
                WorkerEvent::CatalogUpdated(items) => {
                    snap.catalog = items;
                    append_launchpad_apps(&mut snap.catalog, &cfg_store.data.launchpad.custom_apps);
                    let catalog_icon_keys: Vec<String> = snap
                        .catalog
                        .iter()
                        .map(|app| app.icon_key.clone())
                        .filter(|k| !k.is_empty())
                        .collect();
                    gpu.set_catalog_icon_keys(&catalog_icon_keys);
                    if overlays.active == ActiveOverlay::Launchpad {
                        overlays.dirty = true;
                    }
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                    if launchpad_prewarm_icons_pending {
                        launchpad_prewarm_icons_pending = false;
                        if overlays.active != ActiveOverlay::Launchpad {
                            let keys = crate::views::launchpad::all_catalog_keys(
                                &snap.catalog,
                                &cfg_store.data.launchpad,
                            );
                            if !keys.is_empty() {
                                bg.send(WorkerCommand::PreloadLaunchpadIcons(keys));
                            }
                        }
                    }
                }
                WorkerEvent::WallpapersUpdated { list, current } => {
                    logger.debug(
                        "wallpaper",
                        format!("壁纸目录更新: {} 项（当前={}）", list.len(), current),
                    );
                    snap.wallpapers = list;
                    if !current.is_empty() {
                        snap.current_wallpaper = current;
                    }
                    if settings.open
                        && !settings.minimized
                        && (settings.active_tab == 1 || settings.active_tab == 8)
                    {
                        settings.dirty = true;
                    }
                }
                WorkerEvent::OsEnvUpdated {
                    dark_mode,
                    desktop_icons_visible,
                    current_wallpaper,
                } => {
                    let dark_changed =
                        cfg_store.data.theme == "auto" && snap.dark_mode_os != dark_mode;
                    snap.dark_mode_os = dark_mode;
                    snap.desktop_icons_visible = desktop_icons_visible;
                    if !current_wallpaper.is_empty() {
                        snap.current_wallpaper = current_wallpaper;
                    }
                    if dark_changed {
                        menubar.dirty = true;
                        mark_docks_dirty(&mut dock, &mut secondary_docks);
                        island.mark_state_dirty();
                        if cfg_store.data.widgets.enabled {
                            widgets.mark_all_dirty();
                        }
                        if !popovers.active.is_none() {
                            popovers.dirty = true;
                        }
                        if overlays.active != ActiveOverlay::None {
                            overlays.dirty = true;
                        }
                        if widget_gallery.open {
                            widget_gallery.dirty = true;
                        }
                        if stage_any_open(&stage_wall, &secondary_stage_walls) {
                            mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                        }
                        if settings.open && !settings.minimized {
                            settings.dirty = true;
                        }
                    }
                }
                WorkerEvent::LogsUpdated {
                    lines,
                    file_size_kb,
                    log_file_path,
                } => {
                    snap.recent_logs = lines;
                    snap.log_file_size_kb = file_size_kb;
                    if !log_file_path.is_empty() {
                        snap.log_file_path = log_file_path;
                    }
                    if settings.open && !settings.minimized && settings.active_tab == 9 {
                        settings.dirty = true;
                    }
                }
                WorkerEvent::BackdropReady { blur, bmp } => {
                    if blur != cfg_store.data.glass_blur {
                        continue;
                    }
                    if gpu.set_frosted_wallpaper(bmp.width, bmp.height, &bmp.pixels) {
                        menubar.dirty = true;
                        mark_docks_dirty(&mut dock, &mut secondary_docks);
                        if cfg_store.data.widgets.enabled {
                            widgets.mark_all_dirty();
                        }
                        if !popovers.active.is_none() {
                            popovers.dirty = true;
                        }
                        if overlays.active != ActiveOverlay::None {
                            overlays.dirty = true;
                        }
                        if settings.open && !settings.minimized {
                            settings.dirty = true;
                        }
                        if widget_gallery.open {
                            widget_gallery.dirty = true;
                        }
                    }
                }
                WorkerEvent::IconReady(path, bmp) => {
                    if snap.catalog.iter().any(|item| item.icon_key == path) {
                        catalog_textures.insert(path.clone());
                        if overlays.active != ActiveOverlay::Launchpad {
                            trim_pending = true;
                        }
                    }
                    gpu.get_or_upload_bgra(&path, bmp.width, bmp.height, &bmp.pixels);
                    let evicted = gpu.drain_evicted_icon_keys();
                    if !evicted.is_empty() {
                        overlays.invalidate_requested_icons(&evicted);
                        bg.send(WorkerCommand::InvalidateIcons(evicted));
                    }
                    // Only dirty the exact view(s) that actually render this icon category!
                    let is_tray = path.starts_with("tray:")
                        || path.starts_with("win11-snap:")
                        || path.starts_with("tray-hook:");
                    let is_wall = path.starts_with("wall:");
                    let is_win11 = path.starts_with("win11:");
                    if !is_tray && !is_wall {
                        let used_by_dock = is_win11
                            || cfg_store
                                .data
                                .pins
                                .iter()
                                .any(|p| p.path.eq_ignore_ascii_case(&path))
                            || snap.windows.iter().any(|w| {
                                w.exe_path.eq_ignore_ascii_case(&path)
                                    || path
                                        .strip_prefix("hwnd:")
                                        .and_then(|s| s.parse::<isize>().ok())
                                        == Some(w.hwnd)
                            });
                        if used_by_dock {
                            mark_docks_dirty(&mut dock, &mut secondary_docks);
                        }
                    }
                    if !popovers.active.is_none() && (is_tray || !is_wall) {
                        popovers.dirty = true;
                    }
                    if !cfg_store.data.tray.pinned_apps.is_empty()
                        && snap.tray_items.iter().any(|t| {
                            cfg_store.data.tray.is_pinned(&t.pin_key())
                                && (t.icon_key == path || t.exe_path.eq_ignore_ascii_case(&path))
                        })
                    {
                        menubar.dirty = true;
                    }
                    if overlays.active != ActiveOverlay::None && !is_tray && !is_wall {
                        overlays.dirty = true;
                    }
                    if !is_tray && !is_wall {
                        if stage_wall.open && stage_wall.wants_icon(&path) {
                            stage_wall.dirty = true;
                        }
                        for wall in &mut secondary_stage_walls {
                            if wall.open && wall.wants_icon(&path) {
                                wall.dirty = true;
                            }
                        }
                    }
                    if settings.open
                        && !settings.minimized
                        && ((is_wall && settings.active_tab == 1)
                            || (!is_tray && !is_wall && settings.active_tab == 2))
                    {
                        settings.dirty = true;
                    }
                }
                WorkerEvent::StageFrame { hwnd, request, bmp } => {
                    if !session_locked && !snap.shell_suspended() && cfg_store.data.dock.minimized_preview
                        && (stage_wall.wants_capture(hwnd, &request)
                            || secondary_stage_walls.iter().any(|wall| wall.wants_capture(hwnd, &request)))
                        && macdesk_win32::windows::window_belongs_to_process(hwnd, request.pid)
                        && macdesk_win32::windows::is_window_minimized(hwnd)
                    {
                        if let Some(bitmap) = gpu.create_preview_bitmap(bmp.width, bmp.height, &bmp.pixels) {
                            for wall in std::iter::once(&mut stage_wall).chain(secondary_stage_walls.iter_mut()) {
                                if wall.wants_capture(hwnd, &request) {
                                    wall.receive_preview(hwnd, request.pid, &bitmap);
                                }
                            }
                        }
                    }
                }
                WorkerEvent::WindowPreviewReady { hwnd, bmp } => {
                    let upload_start = Instant::now();
                    let dock_wants = matches!(&popovers.active, ActivePopover::DockPreview { hwnds, .. }
                        if hwnds.iter().any(|item| item.0 == hwnd));
                    let pid = snap.windows.iter().find(|w| w.hwnd == hwnd && w.minimized).map_or(0, |w| w.pid);
                    let stage_wants = stage_wall.wants_preview(hwnd, pid)
                        || secondary_stage_walls.iter().any(|wall| wall.wants_preview(hwnd, pid));
                    let mut uploaded = false;
                    if !session_locked && !snap.shell_suspended() && cfg_store.data.dock.minimized_preview
                        && (dock_wants || stage_wants) && macdesk_win32::windows::window_belongs_to_process(hwnd, pid)
                        && macdesk_win32::windows::is_window_minimized(hwnd) && bg.current_preview(hwnd, &bmp)
                    {
                        if dock_wants && gpu.put_window_preview(hwnd, bmp.width, bmp.height, &bmp.pixels) {
                            has_preview_textures = true;
                            popovers.dirty = true;
                            uploaded = true;
                        }
                        if stage_wants {
                            if let Some(bitmap) = gpu.create_preview_bitmap(bmp.width, bmp.height, &bmp.pixels) {
                                stage_wall.receive_preview(hwnd, pid, &bitmap);
                                for wall in &mut secondary_stage_walls {
                                    wall.receive_preview(hwnd, pid, &bitmap);
                                }
                                uploaded = true;
                            }
                        }
                    }
                    if uploaded {
                        preview_uploads += 1;
                        preview_upload_us += upload_start.elapsed().as_micros() as u64;
                    } else {
                        preview_discarded += 1;
                    }
                }
                WorkerEvent::DockLivePreviewFrame { hwnd, bmp } => {
                    let dock_wants = matches!(&popovers.active, ActivePopover::DockPreview { hwnds, .. }
                        if hwnds.iter().any(|item| item.0 == hwnd));
                    let current = bg.current_preview(hwnd, &bmp);
                    if dock_wants
                        && !session_locked
                        && !snap.shell_suspended()
                        && cfg_store.data.dock.experimental_live_minimized
                        && current
                        && gpu.put_window_preview(hwnd, bmp.width, bmp.height, &bmp.pixels)
                    {
                        has_preview_textures = true;
                        popovers.dirty = true;
                    }
                }
                    WorkerEvent::DockLivePreviewEnded { hwnd } => {
                        dock_live_previews.remove(&hwnd);
                        dock_live_attempted.insert(hwnd);
                        if matches!(popovers.active, ActivePopover::DockPreview { .. }) {
                            popovers.dirty = true;
                        }
                    }
                    WorkerEvent::StageHiddenLiveFrame { hwnd, pid, bmp } => {
                        let primary_wants = stage_wall.open && stage_wall.wants_hidden_live(hwnd, pid);
                        let secondary_wants = secondary_stage_walls
                            .iter()
                            .any(|wall| wall.wants_hidden_live(hwnd, pid));
                        if (primary_wants || secondary_wants)
                            && stage_hidden_live
                                .get(&hwnd)
                                .is_some_and(|state| state.pid == pid && state.started)
                            && !session_locked
                            && !snap.shell_suspended()
                            && cfg_store.data.stage_wall.experimental_live_previews
                        {
                            if let Some(bitmap) =
                                gpu.create_preview_bitmap(bmp.width, bmp.height, &bmp.pixels)
                            {
                                if let Some(state) = stage_hidden_live.get_mut(&hwnd) {
                                    state.frames = state.frames.saturating_add(1);
                                    state.failures = 0;
                                }
                                if primary_wants {
                                    stage_wall.receive_hidden_live_frame(hwnd, pid, &bitmap);
                                }
                                for wall in &mut secondary_stage_walls {
                                    if wall.wants_hidden_live(hwnd, pid) {
                                        wall.receive_hidden_live_frame(hwnd, pid, &bitmap);
                                    }
                                }
                            }
                        }
                    }
                    WorkerEvent::StageHiddenLiveEnded { hwnd, pid } => {
                        if let Some(state) = stage_hidden_live.get_mut(&hwnd) {
                            if state.pid == pid {
                                state.started = false;
                                state.failures = state.failures.saturating_add(1);
                                let delay_ms = if state.failures >= 4 {
                                    15_000
                                } else {
                                    400u64 << (state.failures.saturating_sub(1)).min(3)
                                };
                                state.retry_at =
                                    Some(Instant::now() + Duration::from_millis(delay_ms));
                            }
                        }
                        stage_wall.clear_hidden_live_frame(hwnd);
                        for wall in &mut secondary_stage_walls {
                            wall.clear_hidden_live_frame(hwnd);
                        }
                    }
                    WorkerEvent::RecycleCountUpdated(count) => {
                    if snap.stats.recycle_count != count {
                        snap.stats.recycle_count = count;
                        mark_docks_dirty(&mut dock, &mut secondary_docks);
                    }
                }
                WorkerEvent::WindowPreviewsCleared => {
                    stage_wall.clear_previews();
                    for wall in &mut secondary_stage_walls { wall.clear_previews(); }
                    gpu.clear_window_previews();
                    has_preview_textures = false;
                    if matches!(popovers.active, ActivePopover::DockPreview { .. }) {
                        popovers.dirty = true;
                    }
                }
                WorkerEvent::PruneTrayIcons(active_keys) => {
                    let evicted = gpu.prune_stale_tray_bitmaps(&active_keys);
                    if evicted >= 3 {
                        logger.debug(
                            "tray",
                            format!(
                                "批量清理过期托盘 GPU 纹理 {evicted} 个 (当前缓存 {})",
                                gpu.cached_bitmap_count()
                            ),
                        );
                    }
                }
                WorkerEvent::WallpaperApplied(path) => {
                    logger.info("wallpaper", format!("已切换桌面壁纸: {path}"));
                    snap.current_wallpaper = path;
                    // A static wallpaper replaces any live wallpaper that was playing.
                    if cfg_store.data.live_wallpaper.enabled {
                        macdesk_win32::live_wallpaper::stop_live_wallpaper();
                        cfg_store.data.live_wallpaper.enabled = false;
                        queue_save_cfg(&bg, &cfg_store);
                    }
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                WorkerEvent::LiveWallpaperPicked(path) => {
                    let name = std::path::Path::new(&path)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&path)
                        .to_string();
                    logger.info("wallpaper", format!("已启用本地动态壁纸: {path}"));
                    cfg_store.data.live_wallpaper.enabled = true;
                    cfg_store.data.live_wallpaper.active_file = path.clone();
                    cfg_store.data.live_wallpaper.active_id = name.clone();
                    queue_save_cfg(&bg, &cfg_store);
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                WorkerEvent::LiveWallpaperFailed(reason) => {
                    logger.warn("wallpaper", format!("动态壁纸应用失败: {reason}"));
                    snap.recent_logs = logger.read_tail_lines(120);
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                WorkerEvent::WallpaperDownloadFailed { id, reason } => {
                    logger.warn("wallpaper", format!("在线壁纸 {id} 下载失败: {reason}"));
                    snap.recent_logs = logger.read_tail_lines(120);
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                WorkerEvent::PickedAppToPin(path) => {
                    logger.info("dock", format!("用户选择固定应用到程序坞: {path}"));
                    actions.push(AppAction::PinFileToDock(path));
                }
                WorkerEvent::PickedLaunchpadApp(path) => {
                    let config = &mut cfg_store.data.launchpad;
                    config.hidden_apps.retain(|p| !p.eq_ignore_ascii_case(&path));
                    if !config.custom_apps.iter().any(|p| p.eq_ignore_ascii_case(&path)) {
                        config.custom_apps.push(path.clone());
                    }
                    append_launchpad_apps(&mut snap.catalog, std::slice::from_ref(&path));
                    let catalog_icon_keys: Vec<String> = snap
                        .catalog
                        .iter()
                        .map(|app| app.icon_key.clone())
                        .filter(|k| !k.is_empty())
                        .collect();
                    gpu.set_catalog_icon_keys(&catalog_icon_keys);
                    bg.send(WorkerCommand::ExtractIconsBatch(vec![path]));
                    overlays.dirty = true;
                    queue_save_cfg(&bg, &cfg_store);
                }
                    WorkerEvent::Update(event) => {
                    let effects = match event {
                        UpdateEvent::Checked(st) => {
                            update_checks.completed(Instant::now(), &st);
                            update_flow.checked(*st, auto_check)
                        }
                        UpdateEvent::Downloaded { asset, result } => update_flow.download_finished(asset, result),
                        UpdateEvent::Installed { id, result } => update_flow.install_finished(id, result),
                    };
                    run_update_effects(
                        effects, &mut update_flow, &bg, &logger, &mut overlays,
                        &mut cfg_store,
                    );
                    snap.update = update_flow.status().clone();
                    settings.dirty = true;
                }
                WorkerEvent::VolumeOsd { volume, muted } => {
                    let cc_open = matches!(popovers.active, ActivePopover::ControlCenter { .. });
                    let dragging_cc = cc_open && popovers.is_dragging();
                    if !dragging_cc && vol_override_until.is_none_or(|t| Instant::now() >= t) {
                        snap.audio.volume = volume;
                        snap.audio.muted = muted;
                    }
                    if cc_open {
                        popovers.dirty = true;
                    }
                    if !dragging_cc && !snap.native_compatibility {
                        if cfg_store.data.island.enabled && cfg_store.data.island.takeover_osd {
                            island.trigger_osd("音量", volume, muted);
                        } else if cfg_store.data.osd.enabled {
                            overlays.open(ActiveOverlay::Osd {
                                label: "音量".into(),
                                pct: volume,
                                muted,
                                expires_at: Instant::now() + Duration::from_millis(1600),
                            });
                        }
                    }
                }
                WorkerEvent::BrightnessOsd { brightness } => {
                    let cc_open = matches!(popovers.active, ActivePopover::ControlCenter { .. });
                    let dragging_cc = cc_open && popovers.is_dragging();
                    if !dragging_cc && bri_override_until.is_none_or(|t| Instant::now() >= t) {
                        snap.stats.brightness = brightness as i32;
                    }
                    if cc_open {
                        popovers.dirty = true;
                    }
                    if !dragging_cc && !snap.native_compatibility {
                        if cfg_store.data.island.enabled && cfg_store.data.island.takeover_osd {
                            island.trigger_osd("亮度", brightness, false);
                        } else if cfg_store.data.osd.enabled {
                            overlays.open(ActiveOverlay::Osd {
                                label: "亮度".into(),
                                pct: brightness,
                                muted: false,
                                expires_at: Instant::now() + Duration::from_millis(1600),
                            });
                        }
                    }
                }
            }
        }

        // Drain global hotkeys
        let mut had_hotkey = false;
        while let Ok(hk) = hk_rx.try_recv() {
            had_hotkey = true;
            match hk {
                HotkeyEvent::ToggleLaunchpad => actions.push(AppAction::ToggleLaunchpad),
                HotkeyEvent::ToggleSwitcher => actions.push(AppAction::ToggleSwitcher),
                HotkeyEvent::ToggleStageWall => actions.push(AppAction::ToggleStageWallAtCursor),
                HotkeyEvent::StartColorPicker => actions.push(AppAction::StartColorPicker),
                HotkeyEvent::ToggleTaskbar => actions.push(AppAction::ToggleTaskbarTemp),
                HotkeyEvent::SnapLeft => actions.push(AppAction::SnapWindow(SnapLayout::Left)),
                HotkeyEvent::SnapRight => actions.push(AppAction::SnapWindow(SnapLayout::Right)),
                HotkeyEvent::SnapTop => actions.push(AppAction::SnapWindow(SnapLayout::Top)),
                HotkeyEvent::SnapBottom => actions.push(AppAction::SnapWindow(SnapLayout::Bottom)),
                HotkeyEvent::SnapCenter => actions.push(AppAction::SnapWindow(SnapLayout::Center)),
                HotkeyEvent::SnapMaximize => actions.push(AppAction::SnapWindow(SnapLayout::Maximize)),
                HotkeyEvent::PinActiveTop => actions.push(AppAction::PinActiveTop),
                HotkeyEvent::VolumeUp => {
                    actions.push(AppAction::StepMasterVolume(cfg_store.data.osd.volume_step as i32));
                }
                HotkeyEvent::VolumeDown => {
                    actions.push(AppAction::StepMasterVolume(-(cfg_store.data.osd.volume_step as i32)));
                }
                HotkeyEvent::VolumeMute => actions.push(AppAction::ToggleMasterMute),
                HotkeyEvent::WinTap => {
                    logger.debug(
                        "hotkey",
                        format!("单按 Win 键 -> {}", cfg_store.data.keys.win_key_action),
                    );
                    match cfg_store.data.keys.win_key_action.as_str() {
                        "powermenu" => actions.push(AppAction::TogglePowerMenu { centered: true }),
                        "launchpad" => actions.push(AppAction::ToggleLaunchpad),
                        _ => {}
                    }
                }
                HotkeyEvent::WinA => {
                    let log_screen_w = screen_w as f32 / menubar.win.dpi_scale.max(0.5);
                    actions.push(AppAction::ToggleControlCenter(log_screen_w - 220.0));
                }
                HotkeyEvent::ShowDesktop => {
                    // The hook only arms the short re-anchor burst. Widgets stay in the desktop
                    // layer throughout, so this path never promotes them over application windows.
                    if !show_desktop_burst_active() {
                        widget_anchor_burst_until = Some(Instant::now() + Duration::from_millis(1200));
                    }
                }
            }
        }

        // Win+D transition finished: give the desktop-layer anchor a few tight passes while the
        // shell moves its wallpaper host. Widgets remain below every real application window in
        // both shell states, so this burst never needs a topmost promotion.
        //
        // Computed once for the whole iteration: nothing between here and the probe below can change
        // either timer, and the hook atomic is read on the same tick.
        let in_anchor_burst = show_desktop_burst_active()
            || widget_anchor_burst_until.is_some_and(|t| Instant::now() < t);
        let anchor_burst_ended = was_in_anchor_burst && !in_anchor_burst;
        was_in_anchor_burst = in_anchor_burst;

        // Event-driven cursor hit-regions + click-outside dismiss + hot corners!
        // Powered by Win32 Raw Input (`WM_INPUT`), so when mouse is stationary ZERO cursor syscalls run!
        // When moving a 1000Hz gaming mouse in the middle dead-zone of the screen (far from MenuBar/Dock
        // with no popovers/animations active), coalesce to 60Hz (16ms) to slash idle CPU wakeups by >90%,
        // while keeping screen edges, clicks, hover & animations at zero-latency 180Hz!
        let raw_sink_ok = is_raw_mouse_sink_active();
        let (raw_mouse_ev, raw_click) = take_raw_mouse_flags();
        let window_event_pending = has_any_window_event();
        if raw_mouse_ev || raw_click || had_hotkey || window_event_pending {
            last_ui_activity = Instant::now();
        }
        // Zero-cost wake-on-mouse-activity: if any plugged-in 2.4G wireless mouse was asleep on
        // the last scan, schedule ONE debounced re-poll ~900ms after the user moves/clicks so we
        // catch the fresh battery reading while its RF radio is actively awake!
        if (raw_mouse_ev || raw_click)
            && !is_test_run
            && !session_locked
            && !snap.shell_suspended()
            && devices_refresh_due.is_none()
            && has_sleeping_hid_peripherals()
            && last_wake_peripheral_refresh
                .is_none_or(|t| t.elapsed() >= Duration::from_secs(18))
        {
            last_wake_peripheral_refresh = Some(Instant::now());
            devices_refresh_due = Some(Instant::now() + Duration::from_millis(900));
        }
        // Issue #19: Win+D ("show desktop") lifts the shell wallpaper host above the HWND_BOTTOM
        // widgets and never notifies them (WS_EX_NOACTIVATE). During the short burst after Win+D
        // check every frame — the shell raises the host within ~60ms, so a slow probe is a visible
        // blink. Outside the transition keep a short safety net as other applications can change
        // Z-order without sending an event to one of our HWNDs.
        let anchor_interval = if in_anchor_burst {
            Duration::from_millis(16)
        } else if widget_layer_fail_streak >= 3 {
            // 连续失败 = 这些窗口压根进不了桌面层（宿主判定不到等），退避到 1s：
            // 每 120ms 一轮 SetWindowPos + 校验只会白烧 CPU 并拖慢主循环。
            Duration::from_secs(1)
        } else {
            Duration::from_millis(120)
        };
        if (anchor_burst_ended
            || window_event_pending
            || last_widget_anchor_probe.elapsed() >= anchor_interval)
            && !session_locked
            && !snap.shell_suspended()
            && cfg_store.data.widgets.enabled
            && widgets.any_visible()
        {
            last_widget_anchor_probe = Instant::now();
            // Same reconciler in both modes: during the burst it just runs at 60 Hz so the widget
            // lands in the right layer within a frame of the shell's state changing (that state
            // settles ~26 ms after the keypress), instead of up to a probe interval later.
            let (layer_moved, layer_failed) = widgets.reconcile_desktop_layer();
            if layer_failed > 0 {
                widget_layer_fail_streak = widget_layer_fail_streak.saturating_add(1);
            } else {
                widget_layer_fail_streak = 0;
            }
            if layer_failed > 0 && last_widget_layer_log.elapsed() >= Duration::from_secs(5) {
                last_widget_layer_log = Instant::now();
                logger.debug(
                    "widget",
                    format!(
                        "桌面层修复失败 {layer_failed} 个（本次移动 {layer_moved} 个，Z 序稍后重试）"
                    ),
                );
            }
        }
        while focus_blocked_rx.try_recv().is_ok() {
            overlays.open(ActiveOverlay::Notice {
                title: "该窗口以管理员权限运行，系统限制恢复".into(),
                subtitle: "请打开「偏好设置 -> 外观与通用」点击「以管理员身份重启」".into(),
                expires_at: Instant::now() + Duration::from_millis(3600),
            });
        }
        // Issue #17: the revealed native tray flyout also closes on its own (Esc, clicking the
        // desktop, Explorer restarting). Notice that, refresh the settings button, and give the
        // hidden taskbar back so the user is never stuck with a lifted taskbar.
        if last_tray_probe.elapsed() >= Duration::from_millis(220) {
            last_tray_probe = Instant::now();
            let tray_visible = macdesk_win32::windows::native_system_tray_visible();
            if tray_visible {
                native_tray_seen = true;
            } else if native_tray_seen {
                native_tray_seen = false;
                if temp_taskbar_for_tray {
                    temp_taskbar_visible = false;
                    temp_taskbar_for_tray = false;
                    if !is_test_run && !snap.native_compatibility {
                        set_taskbar_mode(primary_taskbar_mode(
                            &cfg_store.data,
                            false,
                            has_secondary_display,
                        ));
                        sync_taskbar_lift(&mut dock, &mut popovers);
                    }
                    overlays.dirty = true;
                }
            }
            if snap.native_tray_visible != tray_visible {
                snap.native_tray_visible = tray_visible;
                if settings.open && !settings.minimized {
                    settings.dirty = true;
                }
                popovers.dirty = true;
            }
        }
        let in_quiet_mid = last_cursor_in_mid
            && popovers.active.is_none()
            && overlays.active == ActiveOverlay::None
            && !island.expanded
            && dock.hovered_uid().is_none();
        // A hidden or rising Dock is itself the edge interaction target. Do not put these raw
        // moves through the middle-of-screen coalescing path, otherwise the first move toward the
        // bottom can wait for the 5–16ms throttle window before the Dock even starts its dwell.
        let dock_needs_immediate_cursor = dock.is_hidden_or_hiding()
            || secondary_docks.iter().any(|secondary| secondary.is_hidden_or_hiding());
        let can_throttle_cursor = raw_mouse_ev
            && !raw_click
            && !first_cursor_sync
            && !prev_any_animating
            && raw_sink_ok
            && !dock_needs_immediate_cursor
            && if in_quiet_mid {
                last_mid_cursor_at.elapsed() < Duration::from_millis(16)
            } else {
                // Cap 1000Hz-8000Hz gaming mouse edge/hover polling to ~200Hz (5ms) when idle
                // - faster than 180Hz VSync (5.55ms), zero latency penalty, 5x-40x fewer wakeups!
                last_edge_cursor_at.elapsed() < Duration::from_millis(5)
            };
        let hot_corner_pending = matches!(hot_corner_dwell, Some((_, _, false)));

        // Fast-path short-circuit for high-polling-rate (1000Hz-8000Hz) WM_INPUT storms:
        // When ONLY a throttled raw mouse move woke us and no UI events/animations/dirty views exist,
        // skip ALL 9+ view locks, ticks, Theme construction, and Local::now() and sleep immediately!
        if can_throttle_cursor
            && !had_bg_event
            && !had_hotkey
            && actions.is_empty()
            && !hot_corner_pending
            && !has_any_window_event()
            && (stage_any_open(&stage_wall, &secondary_stage_walls) || (!menubar.dirty && !dock.dirty && !island.dirty
                && !secondary_menubars.iter().any(|bar| bar.dirty)))
            && !widgets.dirty
            && !popovers.dirty
            && !overlays.dirty
            && !stage_wall.dirty
            && !secondary_stage_walls.iter().any(|wall| wall.dirty)
            && !widget_gallery.dirty
            && !settings.dirty
            && !matches!(overlays.active, ActiveOverlay::ColorPicker)
        {
            let rem_ms = if in_quiet_mid {
                Duration::from_millis(16)
                    .saturating_sub(last_mid_cursor_at.elapsed())
                    .as_millis()
                    .clamp(1, 16) as u32
            } else {
                Duration::from_millis(5)
                    .saturating_sub(last_edge_cursor_at.elapsed())
                    .as_millis()
                    .clamp(1, 5) as u32
            };
            unsafe {
                MsgWaitForMultipleObjectsEx(None, rem_ms, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
            }
            woke_from_sleep = true;
            continue;
        }

        if !stage_wall.open
            && ((!can_throttle_cursor && raw_mouse_ev)
                || raw_click
                || first_cursor_sync
                || prev_any_animating
                || hot_corner_pending
                || (!raw_sink_ok && !session_locked && !snap.shell_suspended()))
        {
            first_cursor_sync = false;
            let now_cursor = Instant::now();
            last_edge_cursor_at = now_cursor;
            let (gx_phys, gy_phys) = get_cursor_pos();
            let scale = menubar.win.dpi_scale.max(0.5);
            let gx = gx_phys as f32 / scale;
            let gy = gy_phys as f32 / scale;
            let log_screen_h = screen_h as f32 / scale;
            last_cursor_in_mid = gy > 68.0 && gy < (log_screen_h - 180.0);
            if last_cursor_in_mid {
                last_mid_cursor_at = now_cursor;
            }
            menubar.update_global_cursor(
                gx,
                gy,
                &cfg_store.data,
                &snap,
                popovers.is_top_popover_open() && popovers.dock_monitor().is_none(),
            );
            for bar in &mut secondary_menubars {
                let dpi = bar.win.dpi_scale.max(0.5);
                bar.update_global_cursor(gx_phys as f32 / dpi, gy_phys as f32 / dpi,
                    &cfg_store.data, &snap, popovers.is_top_popover_open() && popovers.dock_monitor() == bar.monitor_rect());
            }
            dock.update_global_cursor(gx, gy, &cfg_store.data, &cfg_store.data.dock, &snap);
            for secondary in &mut secondary_docks {
                let dpi = secondary.win.dpi_scale.max(0.5);
                secondary.update_global_cursor(gx_phys as f32 / dpi, gy_phys as f32 / dpi, &cfg_store.data, &secondary_config, &snap);
            }
            island.update_global_cursor(gx, gy);
            let preview_dock = popovers.dock_monitor().and_then(|rect|
                secondary_docks.iter().find(|dock| dock.monitor_rect() == rect)).unwrap_or(&dock);
            let preview_scale = popovers.win.dpi_scale.max(0.5);
            if qa_dock_preview_hwnd.is_none() {
                popovers.update_dock_preview_hover(
                    gx_phys as f32 / preview_scale,
                    gy_phys as f32 / preview_scale,
                    preview_dock.hovered_uid(),
                    preview_dock.hovered_has_windows(),
                    preview_dock.is_hidden_or_hiding(),
                );
            }

            // Global Click-Outside Auto-Dismiss for ALL popovers, expanded Dynamic Island, & Widget Gallery!
            let mouse_just_pressed = if raw_sink_ok {
                raw_click
            } else {
                let down = is_any_mouse_button_down();
                let edge = down && !prev_mouse_down;
                prev_mouse_down = down;
                edge
            };
            if mouse_just_pressed {
                if !popovers.active.is_none()
                    && !popovers.is_dragging()
                    && popovers
                        .opened_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(180))
                    && !popovers.contains_screen_point(gx_phys, gy_phys)
                {
                    let clicking_menubar = menubar.is_over_monitor_wing(gx_phys, gy_phys)
                        || secondary_menubars.iter().any(|bar| bar.is_over_monitor_wing(gx_phys, gy_phys));
                    if !clicking_menubar {
                        popovers.close();
                    }
                }
                if island.expanded && !island.contains_screen_point(gx_phys, gy_phys) {
                    island.expanded = false;
                    island.mark_state_dirty();
                }
                if widget_gallery.open
                    && widget_gallery
                        .opened_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(220))
                    && !widget_gallery.contains_screen_point(gx_phys, gy_phys)
                {
                    widget_gallery.close();
                }
                if matches!(overlays.active, ActiveOverlay::Launchpad | ActiveOverlay::Switcher { .. })
                    && overlays
                        .opened_at
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(200))
                    && !overlays.contains_screen_point(gx_phys, gy_phys)
                {
                    overlays.close();
                }
            }

            // Hot Corners detection (strictly bounded to the primary monitor's exact physical rect
            // + 220ms intentional dwell + leave-to-rearm so secondary monitors NEVER trigger Win+D! Issues #9/#10)
            if cfg_store.data.hot_corners.enabled
                && !snap.shell_suspended()
                && !is_any_mouse_button_down()
            {
                let margin_px = (3.0 * scale).round().clamp(3.0, 8.0) as i32;
                let matched = detect_hot_corner_action(
                    gx_phys,
                    gy_phys,
                    mon_rect,
                    margin_px,
                    &cfg_store.data.hot_corners,
                );
                if let Some((corner_id, corner_act)) = matched {
                    let (since, fired) = match hot_corner_dwell {
                        Some((prev_id, prev_since, prev_fired)) if prev_id == corner_id => {
                            (prev_since, prev_fired)
                        }
                        _ => (Instant::now(), false),
                    };
                    if !fired
                        && since.elapsed() >= Duration::from_millis(220)
                        && last_corner_trigger.elapsed() >= Duration::from_millis(900)
                    {
                        match corner_act {
                            "launchpad" => {
                                actions.push(AppAction::ToggleLaunchpad);
                                last_corner_trigger = Instant::now();
                            }
                            "desktop" => {
                                actions.push(AppAction::ShowDesktop);
                                last_corner_trigger = Instant::now();
                            }
                            "stage" => {
                                actions.push(AppAction::ToggleStageWall);
                                last_corner_trigger = Instant::now();
                            }
                            _ => {}
                        }
                        hot_corner_dwell = Some((corner_id, since, true));
                    } else {
                        hot_corner_dwell = Some((corner_id, since, fired));
                    }
                } else {
                    hot_corner_dwell = None;
                }
            } else {
                hot_corner_dwell = None;
            }
        }

        // Handle UI window events ONLY when at least one window pushed an event since last drain
        // (avoids 9-20 mutex locks on idle clock ticks or throttled raw-mouse wakeups!)
        if has_any_window_event() {
            clear_any_window_event();
            menubar.handle_events(&mut actions);
            for bar in &mut secondary_menubars {
                bar.handle_events(&mut actions);
            }
            dock.handle_events(&cfg_store.data.dock, &mut actions);
            for secondary in &mut secondary_docks {
                secondary.handle_events(&secondary_config, &mut actions);
            }
            island.handle_events(&mut actions, &snap.media);
            widgets.handle_events(&mut cfg_store.data, &mut actions);
            let popover_dock_target = popovers.dock_window_menu_target();
            let popover_actions_start = actions.len();
            popovers.handle_events(&snap, &mut actions, &logger);
            if let Some((monitor, inset)) = popover_dock_target {
                wrap_actions_on_monitor(&mut actions[popover_actions_start..], monitor, inset);
            }
            overlays.handle_events(&cfg_store.data, &snap, &mut actions);
            stage_wall.handle_events(&snap, &mut actions);
            for wall in &mut secondary_stage_walls {
                wall.handle_events(&snap, &mut actions);
            }
            widget_gallery.handle_events(&mut actions);
            settings.handle_events(&mut cfg_store.data, &mut actions);
            let visible = settings.open && !settings.minimized && matches!(settings.active_tab, 1 | 8);
            if visible && !wallpaper_page_visible {
                bg.send(WorkerCommand::LoadWallpapers);
            }
            wallpaper_page_visible = visible;
            // Only the diagnostics page displays the application count.
            let wants_catalog = settings.open && !settings.minimized && settings.active_tab == 8;
            if wants_catalog && !catalog_page_visible {
                bg.send(WorkerCommand::LoadCatalog);
            }
            catalog_page_visible = wants_catalog;
        }

        // Forward tray-icon hover enter/leave even when the pointer highlight was cleared
        // by click-through / auto-hide without a fresh window event.
        // Collect first and dispatch every leave before any enter: the same pinned tray
        // item can be rendered on several bars, and pointer hand-off between bars must end
        // as an enter (leave-then-enter), never as enter followed immediately by leave.
        let mut tray_hover_actions = Vec::new();
        menubar.sync_tray_hover(&mut tray_hover_actions);
        for bar in &mut secondary_menubars {
            bar.sync_tray_hover(&mut tray_hover_actions);
        }
        stage_wall.sync_tray_hover(&snap, &mut tray_hover_actions);
        let (leaves, rest): (Vec<_>, Vec<_>) = tray_hover_actions
            .into_iter()
            .partition(|a| matches!(a, AppAction::TrayHover { entered: false, .. }));
        let (enters, pulses): (Vec<_>, Vec<_>) = rest
            .into_iter()
            .partition(|a| matches!(a, AppAction::TrayHover { entered: true, .. }));
        for action in leaves.into_iter().chain(enters).chain(pulses) {
            actions.push(action);
        }

        // Apply update preferences before dispatching timers and queued actions.
        let enabled = allow_auto_check && cfg_store.data.updates.auto_check;
        if enabled != auto_check {
            auto_check = enabled;
            if enabled {
                update_checks = CheckSchedule::new(Instant::now());
            } else {
                let effects = update_flow.cancel_offers();
                run_update_effects(effects, &mut update_flow, &bg, &logger, &mut overlays, &mut cfg_store);
            }
        }
        // Give explicit user actions priority. A busy updater will wake us on completion.
        if actions.is_empty()
            && update_checks.remaining(Instant::now(), auto_check, update_flow.status()) == Some(Duration::ZERO)
        {
            actions.push(AppAction::CheckUpdate);
        }

        // Execute the current action batch. Follow-up actions are queued for the
        // next frame, which lets workflows such as restoring a config reuse the
        // central SaveConfig synchronization path without borrowing the drain.
        if let Some(hwnd) = qa_dock_preview_hwnd {
            if !qa_dock_preview_done && snap.windows.iter().any(|w| w.hwnd == hwnd) {
                logger.info("qa", format!("opening DockPreview for hwnd={hwnd}"));
                actions.push(AppAction::ShowDockPreview {
                    source_uid: "qa:discord".into(),
                    anchor_x: 600.0,
                    app_name: "Discord".into(),
                    hwnds: vec![(hwnd, "Discord".into(), false)],
                });
                qa_dock_preview_done = true;
            }
        }
        let queued_actions = std::mem::take(&mut actions);
        for act in queued_actions {
            let (act, dock_monitor) = match act {
                AppAction::DockOnMonitor { monitor, bottom_inset, action } => (*action, Some((monitor, bottom_inset))),
                action => (action, None),
            };
            let launch_monitor = dock_monitor
                .map(|(rect, _)| rect)
                .filter(|_| cfg_store.data.dock.launch_on_source_monitor);
            match act {
                AppAction::DockOnMonitor { .. } => unreachable!("nested dock action"),
                AppAction::OpenSettings(tab) => open_settings(&mut settings, tab),
                AppAction::OpenSettingsLast => {
                    let tab = settings.active_tab;
                    open_settings(&mut settings, tab);
                }
                AppAction::OpenDockMeters => settings.open_dock_meters(),
                AppAction::ToggleControlCenter(ax) => {
                    popovers.toggle_on_dock_monitor(ActivePopover::ControlCenter { anchor_x: ax }, dock_monitor);
                    if matches!(popovers.active, ActivePopover::ControlCenter { .. }) {
                        bg.send(WorkerCommand::LoadAudioAndBrightness);
                    }
                }
                AppAction::ToggleCalendar(ax) => {
                    popovers.toggle_on_dock_monitor(ActivePopover::Calendar { anchor_x: ax }, dock_monitor);
                }
                AppAction::ToggleNotifications(ax) => {
                    popovers.toggle_on_dock_monitor(ActivePopover::Notifications { anchor_x: ax }, dock_monitor);
                    if matches!(popovers.active, ActivePopover::Notifications { .. }) {
                        bg.send(WorkerCommand::RefreshNotifications);
                    }
                }
                AppAction::ToggleTrayPopover(ax) => {
                    let anchor_x = if dock_monitor.is_none() && ax <= 1.0 {
                        let dpi_s = menubar.win.dpi_scale.max(0.5);
                        (screen_w as f32 / dpi_s - 220.0).max(200.0)
                    } else {
                        ax
                    };
                    popovers.toggle_on_dock_monitor(ActivePopover::Tray { anchor_x }, dock_monitor);
                    if matches!(popovers.active, ActivePopover::Tray { .. }) {
                        bg.send(WorkerCommand::LoadTray);
                    }
                }
                AppAction::ToggleBatteryPopover(ax) => {
                    let anchor_x = if dock_monitor.is_none() && ax <= 1.0 {
                        let dpi_s = menubar.win.dpi_scale.max(0.5);
                        (screen_w as f32 / dpi_s - 220.0).max(200.0)
                    } else {
                        ax
                    };
                    popovers.toggle_on_dock_monitor(ActivePopover::Battery { anchor_x }, dock_monitor);
                    if matches!(popovers.active, ActivePopover::Battery { .. }) {
                        bg.send(WorkerCommand::RefreshPeripherals);
                    }
                }
                AppAction::ToggleAiQuotaPopover(ax) => {
                    let anchor_x = if dock_monitor.is_none() && ax <= 1.0 {
                        let dpi_s = menubar.win.dpi_scale.max(0.5);
                        (screen_w as f32 / dpi_s - 220.0).max(200.0)
                    } else {
                        ax
                    };
                    popovers.toggle_on_dock_monitor(ActivePopover::AiQuota { anchor_x }, dock_monitor);
                }
                AppAction::ToggleDownloadsPopover(ax) => {
                    popovers.toggle_on_dock_monitor(ActivePopover::Downloads { anchor_x: ax }, dock_monitor);
                    if matches!(popovers.active, ActivePopover::Downloads { .. }) {
                        bg.send(WorkerCommand::LoadDownloads);
                    }
                }
                AppAction::TogglePowerMenu { centered } => {
                    popovers.toggle_on_dock_monitor(ActivePopover::PowerMenu { centered }, dock_monitor);
                }
                AppAction::ToggleAppMenu(anchor_x) => {
                    use macdesk_core::state::{DockAppEntry, DockEntryKind};
                    let finder = matches!(snap.active_class.as_str(), "Progman" | "WorkerW" | "Shell_TrayWnd")
                        || Path::new(&snap.active_exe_path).file_name().and_then(|n| n.to_str())
                            .is_some_and(|n| n.eq_ignore_ascii_case("explorer.exe"));
                    let windows = snap.windows.iter().filter(|w|
                        w.exe_path.eq_ignore_ascii_case(&snap.active_exe_path)).cloned().collect();
                    let entry = DockAppEntry {
                        uid: "menubar-active-app".into(),
                        name: if finder { "访达 · 文件资源管理器".into() } else { snap.active_app_name.clone() },
                        exe_path: snap.active_exe_path.clone(),
                        icon_key: snap.active_exe_path.clone(),
                        pinned: false, running: true, active: true, windows,
                        kind: if finder { DockEntryKind::Finder } else { DockEntryKind::App },
                    };
                    popovers.toggle_on_dock_monitor(ActivePopover::AppMenu { anchor_x, entry }, dock_monitor);
                }
                AppAction::ShowDockPreview {
                    source_uid,
                    anchor_x,
                    app_name,
                    hwnds,
                } => {
                    if cfg_store.data.dock.minimized_preview {
                        for (hwnd, _, _) in hwnds.iter().take(5) {
                            if snap
                                .windows
                                .iter()
                                .any(|window| window.hwnd == *hwnd
                                    && !macdesk_core::compatibility::native_compatibility_app(
                                        &cfg_store.data.compatibility, &window.exe_path))
                            {
                                bg.send(WorkerCommand::RequestWindowPreview(*hwnd));
                            }
                        }
                    }
                    popovers.toggle_on_dock_monitor(ActivePopover::DockPreview {
                        source_uid,
                        anchor_x,
                        app_name,
                        hwnds,
                    }, dock_monitor);
                }
                AppAction::ShowDockContextMenu { anchor_x, entry } => {
                    popovers.toggle_on_dock_monitor(ActivePopover::DockContextMenu { anchor_x, entry }, dock_monitor);
                }
                AppAction::ShowWidgetContextMenu {
                    widget_id,
                    anchor_x_phys,
                    anchor_y_phys,
                } => {
                    let (monitor, work) =
                        macdesk_win32::windows::monitor_rects_at(anchor_x_phys, anchor_y_phys);
                    popovers.toggle_on_dock_monitor(
                        ActivePopover::WidgetContextMenu {
                            widget_id,
                            anchor_x_phys,
                            anchor_y_phys,
                            work,
                        },
                        Some((monitor, (monitor.bottom - work.bottom).max(0))),
                    );
                }
                AppAction::ClosePopovers => {
                    logger.info("qa", "ClosePopovers action");
                    popovers.close();
                }
                AppAction::TrayClick { item, right_click } => {
                    if right_click {
                        popovers.keep_tray_open_for_context_menu();
                    } else {
                        popovers.close();
                    }
                    let click_pos = get_cursor_pos();
                    let double_click = {
                        if right_click {
                            last_left_tray_click = None;
                            false
                        } else {
                            let now = Instant::now();
                            let is_double = last_left_tray_click.as_ref().is_some_and(|(id, at)| {
                                *id == item.id
                                    && now.duration_since(*at) <= Duration::from_millis(500)
                            });
                            last_left_tray_click = if is_double {
                                None
                            } else {
                                Some((item.id.clone(), now))
                            };
                            is_double
                        }
                    };
                    bg.send(WorkerCommand::ClickTrayItem { item, right_click, double_click, click_pos });
                }
                AppAction::TrayDoubleClick { item } => {
                    popovers.close();
                    last_left_tray_click = None;
                    let click_pos = get_cursor_pos();
                    bg.send(WorkerCommand::ClickTrayItem {
                        item,
                        right_click: false,
                        double_click: true,
                        click_pos,
                    });
                }
                AppAction::TrayHover { item, entered } => {
                    bg.send(WorkerCommand::HoverTrayItem { item, entered });
                }
                AppAction::TrayHoverPulse { item } => {
                    bg.send(WorkerCommand::PulseTrayHover { item });
                }
                AppAction::SetTrayViewMode(mode) => {
                    cfg_store.data.tray.view_mode = mode;
                    queue_save_cfg(&bg, &cfg_store);
                    popovers.dirty = true;
                }
                AppAction::TogglePinTrayItem(key) => {
                    cfg_store.data.tray.toggle_pin(key);
                    queue_save_cfg(&bg, &cfg_store);
                    sync_pinned_gpu_keys(&mut gpu, &cfg_store.data, &snap);
                    menubar.dirty = true;
                    popovers.dirty = true;
                    if settings.open && !settings.minimized && settings.active_tab == 3 {
                        settings.dirty = true;
                    }
                }
                AppAction::ClearPinnedTrayItems => {
                    cfg_store.data.tray.pinned_apps.clear();
                    queue_save_cfg(&bg, &cfg_store);
                    sync_pinned_gpu_keys(&mut gpu, &cfg_store.data, &snap);
                    menubar.dirty = true;
                    if matches!(popovers.active, ActivePopover::Tray { .. }) {
                        popovers.dirty = true;
                    }
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::OpenNativeTray | AppAction::CloseNativeTray => {
                    // Issue #17: the native overflow flyout (and the taskbar we lift for it) has no
                    // close affordance of its own, so the same entry point has to toggle both back.
                    let wants_close = matches!(act, AppAction::CloseNativeTray)
                        || macdesk_win32::windows::native_system_tray_visible();
                    if wants_close {
                        let closed = macdesk_win32::windows::close_native_system_tray();
                        snap.native_tray_visible = false;
                        native_tray_seen = false;
                        if closed {
                            logger.info("tray", "已关闭 Windows 原生托盘");
                        }
                        if temp_taskbar_for_tray {
                            temp_taskbar_visible = false;
                            temp_taskbar_for_tray = false;
                            if !is_test_run && !snap.native_compatibility {
                                set_taskbar_mode(primary_taskbar_mode(
                                    &cfg_store.data,
                                    false,
                                    has_secondary_display,
                                ));
                                sync_taskbar_lift(&mut dock, &mut popovers);
                            }
                        }
                    } else {
                        if !is_test_run
                            && cfg_store.data.taskbar.mode == "hidden"
                            && !temp_taskbar_visible
                        {
                            temp_taskbar_visible = true;
                            temp_taskbar_for_tray = true;
                            native_tray_seen = false;
                            set_taskbar_guard_hidden(false);
                            set_taskbar_mode("normal");
                            sync_taskbar_lift(&mut dock, &mut popovers);
                        }
                        bg.send(WorkerCommand::OpenNativeTray);
                    }
                    settings.dirty = true;
                    popovers.dirty = true;
                }
                AppAction::ApplyStylePreset(preset) => {
                    let prev_blur = cfg_store.data.glass_blur;
                    match preset.as_str() {
                        "macos_frosted" => {
                            cfg_store.data.glass_style = "frosted".into();
                            cfg_store.data.glass_blur = 60;
                            cfg_store.data.glass_opacity = 78;
                            cfg_store.data.icon_style = "macos".into();
                            cfg_store.data.menubar.logo_style = "macdesk".into();
                            cfg_store.data.solid_settings = true;
                        }
                        "macos_liquid" => {
                            cfg_store.data.glass_style = "liquid".into();
                            cfg_store.data.glass_blur = 72;
                            cfg_store.data.glass_opacity = 62;
                            cfg_store.data.icon_style = "macos".into();
                            cfg_store.data.menubar.logo_style = "macdesk".into();
                            cfg_store.data.solid_settings = true;
                        }
                        "win11_mica" => {
                            cfg_store.data.glass_style = "mica".into();
                            cfg_store.data.glass_blur = 52;
                            cfg_store.data.glass_opacity = 84;
                            cfg_store.data.icon_style = "win11".into();
                            cfg_store.data.menubar.logo_style = "win11".into();
                            cfg_store.data.solid_settings = true;
                        }
                        "win11_acrylic" => {
                            cfg_store.data.glass_style = "acrylic".into();
                            cfg_store.data.glass_blur = 68;
                            cfg_store.data.glass_opacity = 74;
                            cfg_store.data.icon_style = "win11".into();
                            cfg_store.data.menubar.logo_style = "win11".into();
                            cfg_store.data.solid_settings = true;
                        }
                        _ => {}
                    }
                    if cfg_store.data.icon_style == "win11" && !win11_icons_requested {
                        win11_icons_requested = true;
                        bg.send(WorkerCommand::ExtractWin11Icons(win11_icon_kinds()));
                    }
                    if cfg_store.data.glass_blur != prev_blur {
                        backdrop_due_at = Some(Instant::now());
                    }
                    queue_save_cfg(&bg, &cfg_store);
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    menubar.dirty = true;
                    mark_docks_dirty(&mut dock, &mut secondary_docks);
                    island.mark_state_dirty();
                    if cfg_store.data.widgets.enabled {
                        widgets.mark_all_dirty();
                    }
                    if !popovers.active.is_none() {
                        popovers.dirty = true;
                    }
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::ApplyBeautifyPreset(preset) => {
                    // Keep these presets outcome-driven. They only touch the shell
                    // arrangement and visual style, leaving wallpaper, widgets, and
                    // startup preference exactly as the user configured them.
                    if !is_known_beautify_preset(&preset) {
                        logger.warn("settings", format!("忽略未知的一键美化方案：{preset}"));
                        continue;
                    }
                    let hide_desktop_icons = true;
                    let taskbar_mode = "hidden";
                    let secondary_taskbar_mode = SecondaryTaskbarMode::Hide;
                    cfg_store.data.dock.enabled = true;
                    // Keep both shell surfaces visible until they overlap real app content,
                    // then hide them automatically and restore them when the obstruction clears.
                    cfg_store.data.dock.auto_hide = false;
                    cfg_store.data.dock.hide_mode = "dodge".into();
                    cfg_store.data.dock.reserve = false;
                    cfg_store.data.menubar.enabled = true;
                    cfg_store.data.menubar.hide_mode = "dodge".into();
                    cfg_store.data.menubar.reserve = true;
                    cfg_store.data.glass_style = "frosted".into();
                    cfg_store.data.glass_blur = 60;
                    cfg_store.data.glass_opacity = 78;
                    cfg_store.data.icon_style = "macos".into();
                    cfg_store.data.menubar.logo_style = "macdesk".into();
                    cfg_store.data.solid_settings = true;

                    if hide_desktop_icons && snap.desktop_icons_visible {
                        snap.desktop_icons_visible = false;
                        bg.send(WorkerCommand::ToggleDesktopIcons);
                    }
                    let previous_mode = cfg_store.data.taskbar.mode.clone();
                    temp_taskbar_visible = false;
                    cfg_store.data.taskbar.mode = taskbar_mode.into();
                    cfg_store.data.taskbar.secondary_mode = secondary_taskbar_mode;
                    let explicit_disable_autohide = cfg_store.data.taskbar.mode == "normal"
                        && previous_mode == "autohide";
                    if !is_test_run && !snap.native_compatibility {
                        set_taskbar_mode_explicit(&cfg_store.data.taskbar.mode, explicit_disable_autohide);
                    }
                    pre_compat_taskbar_visible = false;
                    refresh_secondary_docks = true;
                    if smoke_test_secs.is_none() {
                        sync_appbars(
                            &cfg_store.data,
                            menubar.win.dpi_scale,
                            &own_hwnd_set,
                            true,
                            snap.native_compatibility,
                        );
                        sync_taskbar_lift(&mut dock, &mut popovers);
                        last_appbar_sig = (
                            cfg_store.data.menubar.enabled,
                            cfg_store.data.menubar.reserve,
                            cfg_store.data.menubar.hide_mode.clone(),
                            cfg_store.data.dock.enabled,
                            cfg_store.data.dock.reserve,
                            cfg_store.data.dock.hide_mode.clone(),
                            cfg_store.data.dock.icon_size.round() as i32,
                            cfg_store.data.dock.bottom_offset.round() as i32,
                            cfg_store.data.taskbar.mode.clone(),
                        );
                    }
                    queue_save_cfg(&bg, &cfg_store);
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    menubar.sync_hide_target(&cfg_store.data, &snap, popovers.is_top_popover_open());
                    dock.sync_hide_target(&cfg_store.data, &cfg_store.data.dock, &snap);
                    menubar.dirty = true;
                    mark_docks_dirty(&mut dock, &mut secondary_docks);
                    island.mark_state_dirty();
                    if cfg_store.data.widgets.enabled || widgets.any_visible() {
                        widgets.mark_all_dirty();
                    }
                    popovers.dirty = true;
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::SetIconStyle(style) => {
                    if matches!(style.as_str(), "macos" | "win11") {
                        cfg_store.data.icon_style = style;
                        if cfg_store.data.icon_style == "win11" && !win11_icons_requested {
                            win11_icons_requested = true;
                            bg.send(WorkerCommand::ExtractWin11Icons(win11_icon_kinds()));
                        }
                        queue_save_cfg(&bg, &cfg_store);
                        bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                        mark_docks_dirty(&mut dock, &mut secondary_docks);
                        if !popovers.active.is_none() {
                            popovers.dirty = true;
                        }
                        if settings.open && !settings.minimized {
                            settings.dirty = true;
                        }
                    }
                }
                AppAction::CompleteOnboarding => {
                    cfg_store.is_first_launch = false;
                    queue_save_cfg(&bg, &cfg_store);
                    popovers.close();
                }
                AppAction::ApplyWallpaper(path) => {
                    bg.send(WorkerCommand::ApplyWallpaper(path));
                }
                AppAction::DownloadWallpaper { id, url, target } => {
                    logger.info("wallpaper", format!("开始下载在线壁纸 {id}"));
                    bg.send(WorkerCommand::DownloadWallpaper { id, url, target });
                }
                AppAction::PickLocalWallpaper => {
                    bg.send(WorkerCommand::PickLocalWallpaper);
                }
                AppAction::PickLiveWallpaper => {
                    bg.send(WorkerCommand::PickLiveWallpaper);
                }
                AppAction::StopLiveWallpaper => {
                    macdesk_win32::live_wallpaper::stop_live_wallpaper();
                    if cfg_store.data.live_wallpaper.enabled {
                        cfg_store.data.live_wallpaper.enabled = false;
                        logger.info("wallpaper", "已停止动态壁纸");
                        queue_save_cfg(&bg, &cfg_store);
                    }
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::RestoreOriginalWallpaper => {
                    if let Some(orig) = &cfg_store.data.original {
                        if !orig.wallpaper_path.is_empty() {
                            bg.send(WorkerCommand::ApplyWallpaper(orig.wallpaper_path.clone()));
                        }
                    }
                }
                AppAction::OpenWallpapersFolder => {
                    let dir = macdesk_win32::wallpapers::wallpapers_dir();
                    let _ = std::fs::create_dir_all(&dir);
                    open_explorer(dir.to_str());
                }
                AppAction::PickCustomAppForDock => {
                    bg.send(WorkerCommand::PickCustomApp { launchpad: false });
                }
                AppAction::PickCustomAppForLaunchpad => {
                    bg.send(WorkerCommand::PickCustomApp { launchpad: true });
                }
                AppAction::RemoveLaunchpadApp(path) => {
                    let config = &mut cfg_store.data.launchpad;
                    let was_manual = config.custom_apps.iter().any(|p| p.eq_ignore_ascii_case(&path));
                    config.custom_apps.retain(|p| !p.eq_ignore_ascii_case(&path));
                    if was_manual {
                        snap.catalog.retain(|app| !app.path.eq_ignore_ascii_case(&path));
                        bg.send(WorkerCommand::LoadCatalog);
                    }
                    let catalog_icon_keys: Vec<String> = snap
                        .catalog
                        .iter()
                        .map(|app| app.icon_key.clone())
                        .filter(|k| !k.is_empty())
                        .collect();
                    gpu.set_catalog_icon_keys(&catalog_icon_keys);
                    if !config.hidden_apps.iter().any(|p| p.eq_ignore_ascii_case(&path)) {
                        config.hidden_apps.push(path.clone());
                    }
                    for category in &mut config.categories {
                        category.app_paths.retain(|p| !p.eq_ignore_ascii_case(&path));
                    }
                    overlays.dirty = true;
                    queue_save_cfg(&bg, &cfg_store);
                }
                AppAction::RestoreLaunchpadApps => {
                    cfg_store.data.launchpad.hidden_apps.clear();
                    overlays.dirty = true;
                    queue_save_cfg(&bg, &cfg_store);
                }
                AppAction::ToggleDockSystemIcon(which) => {
                    match which {
                        "finder" => cfg_store.data.dock.show_finder = !cfg_store.data.dock.show_finder,
                        "launchpad" => cfg_store.data.dock.show_launchpad = !cfg_store.data.dock.show_launchpad,
                        "downloads" => cfg_store.data.dock.show_downloads = !cfg_store.data.dock.show_downloads,
                        "trash" => cfg_store.data.dock.show_trash = !cfg_store.data.dock.show_trash,
                        "settings" => cfg_store.data.dock.show_settings = !cfg_store.data.dock.show_settings,
                        _ => {}
                    }
                    queue_save_cfg(&bg, &cfg_store);
                    mark_docks_dirty(&mut dock, &mut secondary_docks);
                    settings.dirty = true;
                }
                AppAction::RequestCatalogIcons(paths) => {
                    bg.send(WorkerCommand::ExtractIconsBatch(paths));
                }
                AppAction::LaunchpadCreateCategory(name) => {
                    let trimmed = name.trim().to_string();
                    if !trimmed.is_empty()
                        && cfg_store.data.launchpad.categories.len() < 8
                        && !cfg_store
                            .data
                            .launchpad
                            .categories
                            .iter()
                            .any(|c| c.name.eq_ignore_ascii_case(&trimmed))
                    {
                        cfg_store.data.launchpad.categories.push(LaunchpadCategory {
                            id: format!("cat-{}", chrono::Utc::now().timestamp_millis()),
                            name: trimmed,
                            app_paths: Vec::new(),
                        });
                        bg.send(WorkerCommand::SaveConfigDisk {
                            dir: cfg_store.data_dir().to_path_buf(),
                            cfg: Box::new(cfg_store.data.clone()),
                        });
                        overlays.dirty = true;
                    }
                }
                AppAction::LaunchpadDeleteCategory(id) => {
                    let before = cfg_store.data.launchpad.categories.len();
                    cfg_store.data.launchpad.categories.retain(|c| c.id != id);
                    if cfg_store.data.launchpad.categories.len() != before {
                        bg.send(WorkerCommand::SaveConfigDisk {
                            dir: cfg_store.data_dir().to_path_buf(),
                            cfg: Box::new(cfg_store.data.clone()),
                        });
                        overlays.dirty = true;
                    }
                }
                AppAction::LaunchpadRenameCategory { id, name } => {
                    let trimmed = name.trim().to_string();
                    if !trimmed.is_empty() {
                        if let Some(cat) = cfg_store
                            .data
                            .launchpad
                            .categories
                            .iter_mut()
                            .find(|c| c.id == id)
                        {
                            cat.name = trimmed;
                            bg.send(WorkerCommand::SaveConfigDisk {
                                dir: cfg_store.data_dir().to_path_buf(),
                                cfg: Box::new(cfg_store.data.clone()),
                            });
                            overlays.dirty = true;
                        }
                    }
                }
                AppAction::LaunchpadToggleAppCategory { cat_id, app_path } => {
                    if let Some(cat) = cfg_store
                        .data
                        .launchpad
                        .categories
                        .iter_mut()
                        .find(|c| c.id == cat_id)
                    {
                        if let Some(pos) = cat
                            .app_paths
                            .iter()
                            .position(|p| p.eq_ignore_ascii_case(&app_path))
                        {
                            cat.app_paths.remove(pos);
                        } else {
                            cat.app_paths.push(app_path);
                        }
                        bg.send(WorkerCommand::SaveConfigDisk {
                            dir: cfg_store.data_dir().to_path_buf(),
                            cfg: Box::new(cfg_store.data.clone()),
                        });
                        overlays.dirty = true;
                    }
                }
                AppAction::OpenWidgetGallery => {
                    widget_gallery.open_gallery();
                    if !snap.weather_by_city.contains_key("auto") {
                        bg.send(WorkerCommand::FetchWeather {
                            key: "auto".into(),
                            city: "自动定位".into(),
                        });
                    }
                }
                AppAction::OpenWidgetEditor(id) => {
                    if let Some(item) = cfg_store.data.widgets.items.iter().find(|w| w.id == id).cloned() {
                        overlays.open_widget_editor(&item);
                    }
                }
                AppAction::WidgetAdd {
                    kind,
                    size,
                    title,
                    subtitle,
                } => {
                    let id = format!("w-{}-{}", kind, chrono::Utc::now().timestamp_millis());
                    let is_weather = kind == "weather";
                    let weather_city = title.clone();
                    cfg_store.data.widgets.enabled = true;
                    cfg_store.data.widgets.items.push(WidgetItemConfig {
                        id,
                        kind,
                        size,
                        title,
                        subtitle,
                        checked_mask: 0,
                        x: None,
                        y: None,
                        accent: String::new(),
                        ..Default::default()
                    });
                    queue_save_cfg(&bg, &cfg_store);
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    if is_weather {
                        let key = macdesk_win32::weather::normalize_weather_city_key(&weather_city);
                        bg.send(WorkerCommand::FetchWeather {
                            key,
                            city: weather_city,
                        });
                    }
                    widgets.mark_all_dirty();
                    if widget_gallery.open {
                        widget_gallery.dirty = true;
                    }
                    settings.dirty = true;
                }
                AppAction::WidgetSetTypography { id, family, size, bold } => {
                    if let Some(item) = cfg_store.data.widgets.items.iter_mut().find(|w| w.id == id) {
                        item.font_family = family;
                        item.font_size = size.clamp(11.0, 22.0);
                        item.font_bold = bold;
                        widgets.mark_id_dirty(&id);
                        settings.dirty = true;
                        queue_save_cfg(&bg, &cfg_store);
                        bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    }
                }
                AppAction::WidgetUpdateContent {
                    id,
                    title,
                    subtitle,
                } => {
                    let mut fetch_city: Option<String> = None;
                    // Todo text and checkmarks are always saved together by WidgetUpdateTodo.
                    if let Some(item) = cfg_store.data.widgets.items.iter_mut().find(|w| w.id == id && w.kind != "todo") {
                        item.title = title.clone();
                        item.subtitle = subtitle;
                        if item.kind == "weather" {
                            cfg_store.data.widgets.weather_city = title.clone();
                            fetch_city = Some(title);
                        }
                        bg.send(WorkerCommand::SaveConfigDisk {
                            dir: cfg_store.data_dir().to_path_buf(),
                            cfg: Box::new(cfg_store.data.clone()),
                        });
                        bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                        if let Some(city) = fetch_city {
                            let key = macdesk_win32::weather::normalize_weather_city_key(&city);
                            bg.send(WorkerCommand::FetchWeather { key, city });
                        }
                        widgets.mark_all_dirty();
                        if settings.open && !settings.minimized {
                            settings.dirty = true;
                        }
                    }
                }
                AppAction::WidgetRemove(id) => {
                    cfg_store.data.widgets.items.retain(|w| w.id != id);
                    queue_save_cfg(&bg, &cfg_store);
                    widgets.mark_all_dirty();
                    if widget_gallery.open {
                        widget_gallery.dirty = true;
                    }
                    settings.dirty = true;
                }
                AppAction::WidgetMove { id, delta } => {
                    let list = &mut cfg_store.data.widgets.items;
                    if let Some(pos) = list.iter().position(|w| w.id == id) {
                        let target = (pos as isize + delta as isize)
                            .clamp(0, list.len().saturating_sub(1) as isize)
                            as usize;
                        if target != pos {
                            let item = list.remove(pos);
                            list.insert(target, item);
                            queue_save_cfg(&bg, &cfg_store);
                            widgets.mark_all_dirty();
                            settings.dirty = true;
                        }
                    }
                }
                AppAction::WidgetToggleSize(id) => {
                    if let Some(item) = cfg_store.data.widgets.items.iter_mut().find(|w| w.id == id) {
                        item.size = next_widget_size(&item.size).into();
                        widgets.relocate_if_overlapping(
                            &mut cfg_store.data,
                            &id,
                            menubar.win.dpi_scale,
                        );
                        queue_save_cfg(&bg, &cfg_store);
                        if matches!(popovers.active, ActivePopover::WidgetContextMenu { .. }) {
                            popovers.dirty = true;
                        }
                        if settings.open && !settings.minimized {
                            settings.dirty = true;
                        }
                    }
                }
                AppAction::WidgetSetSize { id, size } => {
                    if let Some(item) = cfg_store.data.widgets.items.iter_mut().find(|w| w.id == id) {
                        if item.size != size {
                            item.size = size;
                            widgets.relocate_if_overlapping(
                                &mut cfg_store.data,
                                &id,
                                menubar.win.dpi_scale,
                            );
                            queue_save_cfg(&bg, &cfg_store);
                            if matches!(popovers.active, ActivePopover::WidgetContextMenu { .. }) {
                                popovers.dirty = true;
                            }
                            if settings.open && !settings.minimized {
                                settings.dirty = true;
                            }
                        }
                    }
                }
                AppAction::WidgetCycleAccent(id) => {
                    if let Some(item) = cfg_store.data.widgets.items.iter_mut().find(|w| w.id == id) {
                        item.accent = next_widget_accent(&item.accent).into();
                        queue_save_cfg(&bg, &cfg_store);
                        widgets.mark_id_dirty(&id);
                        if matches!(popovers.active, ActivePopover::WidgetContextMenu { .. }) {
                            popovers.dirty = true;
                        }
                        if settings.open && !settings.minimized {
                            settings.dirty = true;
                        }
                    }
                }
                AppAction::WidgetSetAccent { id, accent } => {
                    if let Some(item) = cfg_store.data.widgets.items.iter_mut().find(|w| w.id == id) {
                        if item.accent != accent {
                            item.accent = accent;
                            queue_save_cfg(&bg, &cfg_store);
                            widgets.mark_id_dirty(&id);
                            if matches!(popovers.active, ActivePopover::WidgetContextMenu { .. }) {
                                popovers.dirty = true;
                            }
                            if settings.open && !settings.minimized {
                                settings.dirty = true;
                            }
                        }
                    }
                }
                AppAction::WidgetToggleLock => {
                    cfg_store.data.widgets.locked = !cfg_store.data.widgets.locked;
                    queue_save_cfg(&bg, &cfg_store);
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::WidgetSaveLayoutOnly => {
                    // Silent disk persistence after dragging a single widget — zero repaint flash!
                    queue_save_cfg(&bg, &cfg_store);
                }
                AppAction::WidgetToggleTodo { id, bit } => {
                    if let Some(flag) = 1u32.checked_shl(bit)
                        && let Some(item) = cfg_store.data.widgets.items.iter_mut().find(|w| w.id == id && w.kind == "todo")
                    {
                        item.checked_mask ^= flag;
                        queue_save_cfg(&bg, &cfg_store);
                        widgets.mark_kind_dirty("todo");
                    }
                }
                AppAction::WidgetTodoDeleteItem { id, index } => {
                    if let Some(item) = cfg_store.data.widgets.items.iter_mut().find(|w| w.id == id && w.kind == "todo") {
                        let (sub, mask) = todo_delete_at(&item.subtitle, item.checked_mask, index);
                        item.subtitle = sub;
                        item.checked_mask = mask;
                        queue_save_cfg(&bg, &cfg_store);
                        widgets.mark_kind_dirty("todo");
                    }
                }
                AppAction::WidgetTodoClearDone(id) => {
                    if let Some(item) = cfg_store.data.widgets.items.iter_mut().find(|w| w.id == id && w.kind == "todo") {
                        let (sub, mask) = todo_clear_done(&item.subtitle, item.checked_mask);
                        item.subtitle = sub;
                        item.checked_mask = mask;
                        queue_save_cfg(&bg, &cfg_store);
                        widgets.mark_kind_dirty("todo");
                    }
                }
                AppAction::WidgetUpdateTodo {
                    id,
                    title,
                    subtitle,
                    checked_mask,
                } => {
                    if let Some(item) = cfg_store.data.widgets.items.iter_mut().find(|w| w.id == id && w.kind == "todo") {
                        item.title = title;
                        item.subtitle = subtitle;
                        item.checked_mask = checked_mask;
                        queue_save_cfg(&bg, &cfg_store);
                        bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                        widgets.mark_kind_dirty("todo");
                        if settings.open && !settings.minimized {
                            settings.dirty = true;
                        }
                    }
                }
                AppAction::WidgetResetPosition => {
                    widgets.reset_positions(&mut cfg_store.data);
                    queue_save_cfg(&bg, &cfg_store);
                }
                AppAction::ToggleLaunchpad => {
                    if overlays.active == ActiveOverlay::Launchpad {
                        logger.debug("ui", "关闭悬浮启动台");
                        overlays.close();
                    } else {
                        logger.debug("ui", "打开悬浮启动台");
                        overlays.open(ActiveOverlay::Launchpad);
                        launchpad_prewarm_at = None;
                        launchpad_prewarm_icons_pending = false;
                        bg.send(WorkerCommand::LoadCatalog);
                    }
                }
                AppAction::ToggleSwitcher => {
                    if matches!(overlays.active, ActiveOverlay::Switcher { .. }) {
                        overlays.close();
                    } else {
                        overlays.open(ActiveOverlay::Switcher { selected_idx: 0 });
                    }
                }
                AppAction::RequestStagePreview { hwnd, request } => {
                    let pid = request.pid;
                    if !session_locked && !snap.shell_suspended() && cfg_store.data.dock.minimized_preview
                        && (stage_wall.wants_capture(hwnd, &request)
                            || secondary_stage_walls.iter().any(|wall| wall.wants_capture(hwnd, &request)))
                        && macdesk_win32::windows::window_belongs_to_process(hwnd, pid)
                        && macdesk_win32::windows::is_window_minimized(hwnd)
                    {
                        bg.send(WorkerCommand::RequestStagePreview(hwnd, request));
                    }
                }
                AppAction::ToggleStageWall => {
                    overlays.close();
                    popovers.close();
                    let target = dock_monitor
                        .map(|(monitor, _)| monitor)
                        .unwrap_or_else(|| get_primary_monitor_rects().0);
                    let plan = plan_stage_toggle_for_current_topology(
                        target,
                        &cfg_store.data,
                        &stage_wall,
                        &secondary_stage_walls,
                    );
                    apply_stage_toggle_plan(
                        plan,
                        &cfg_store.data,
                        &mut stage_wall,
                        &mut secondary_stage_walls,
                        &mut own_hwnd_set,
                        &bg,
                        &logger,
                    );
                }
                AppAction::ToggleStageWallOn { monitor } => {
                    overlays.close();
                    popovers.close();
                    let plan = plan_stage_toggle_for_current_topology(
                        monitor,
                        &cfg_store.data,
                        &stage_wall,
                        &secondary_stage_walls,
                    );
                    apply_stage_toggle_plan(
                        plan,
                        &cfg_store.data,
                        &mut stage_wall,
                        &mut secondary_stage_walls,
                        &mut own_hwnd_set,
                        &bg,
                        &logger,
                    );
                }
                AppAction::ToggleStageWallAtCursor => {
                    overlays.close();
                    popovers.close();
                    let (cursor_x, cursor_y) = get_cursor_pos();
                    let (target, _) =
                        macdesk_win32::windows::monitor_rects_at(cursor_x, cursor_y);
                    let plan = plan_stage_toggle_for_current_topology(
                        target,
                        &cfg_store.data,
                        &stage_wall,
                        &secondary_stage_walls,
                    );
                    apply_stage_toggle_plan(
                        plan,
                        &cfg_store.data,
                        &mut stage_wall,
                        &mut secondary_stage_walls,
                        &mut own_hwnd_set,
                        &bg,
                        &logger,
                    );
                }
                AppAction::CloseStageWall { monitor, secondary } => {
                    if secondary {
                        let close_started = Instant::now();
                        let closed = remove_secondary_stage_wall(
                            monitor,
                            &mut secondary_stage_walls,
                            &mut own_hwnd_set,
                            &bg,
                        );
                        if closed {
                            logger.info(
                                "stage",
                                format!(
                                    "台前驾驶舱[副屏 @{},{}] -> 关闭（其他已打开的屏保持）close_ms={:.1}",
                                    monitor.left, monitor.top
                                    , close_started.elapsed().as_secs_f32() * 1000.0
                                ),
                            );
                        }
                    } else if stage_wall.open {
                        let close_started = Instant::now();
                        stage_wall.close();
                        logger.info(
                            "stage",
                            format!(
                                "台前驾驶舱[主屏] -> 关闭（其他已打开的屏保持）close_ms={:.1}",
                                close_started.elapsed().as_secs_f32() * 1000.0
                            ),
                        );
                    }
                    reconcile_stage_primary_filter(&mut stage_wall, &secondary_stage_walls);
                    sync_stage_transfer_targets(&mut stage_wall, &mut secondary_stage_walls);
                }
                AppAction::ToggleStageChainRule { from, to } => {
                    if !from.is_empty() && !to.is_empty() && from != to {
                        let rules = &mut cfg_store.data.stage_wall.chain_rules;
                        if let Some(index) = rules
                            .iter()
                            .position(|rule| rule.from == from && rule.to == to)
                        {
                            rules.remove(index);
                        } else {
                            rules.push(StageChainRule { from, to });
                        }
                        cfg_store.data.stage_wall.set_chain_mode("custom");
                        queue_save_cfg(&bg, &cfg_store);
                        bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                        mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                        if settings.open {
                            settings.dirty = true;
                        }
                    }
                }
                AppAction::ResetStageChainRules => {
                    cfg_store.data.stage_wall.chain_rules.clear();
                    cfg_store.data.stage_wall.normalize_chain_settings();
                    queue_save_cfg(&bg, &cfg_store);
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    if settings.open {
                        settings.dirty = true;
                    }
                }
                AppAction::TransferStageWindow { hwnd, target } => {
                    let mut source_primary = false;
                    let mut source_secondary: Option<usize> = None;
                    if stage_wall.release_window_for_transfer(hwnd) {
                        source_primary = true;
                    } else {
                        for (index, wall) in secondary_stage_walls.iter_mut().enumerate() {
                            if wall.release_window_for_transfer(hwnd) {
                                source_secondary = Some(index);
                                break;
                            }
                        }
                    }
                    if source_primary || source_secondary.is_some() {
                        macdesk_win32::windows::reveal_window_for_transfer(hwnd);
                        let moved = macdesk_win32::windows::move_window_to_monitor(hwnd, target)
                            || macdesk_win32::windows::force_move_window_to_monitor(hwnd, target);
                        if moved {
                            macdesk_win32::windows::schedule_monitor_correction(hwnd, target);
                            refresh_snapshot_after_stage_transfer(
                                &mut snap,
                                &cfg_store.data,
                                &own_hwnd_set,
                                menubar.win.dpi_scale,
                            );
                            if stage_wall.monitor_rect() == target {
                                stage_wall.reveal_incoming_window(hwnd);
                            }
                            for wall in &mut secondary_stage_walls {
                                if wall.monitor_rect() == target {
                                    wall.reveal_incoming_window(hwnd);
                                    break;
                                }
                            }
                            logger.info(
                                "stage",
                                format!(
                                    "台前窗口 hwnd={hwnd} 已送往另一块显示器 @{},{}",
                                    target.left, target.top
                                ),
                            );
                            mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                            bg.send(WorkerCommand::RefreshNow);
                        } else {
                            if source_primary {
                                stage_wall.cancel_transfer_handoff(hwnd);
                            } else if let Some(index) = source_secondary {
                                if let Some(wall) = secondary_stage_walls.get_mut(index) {
                                    wall.cancel_transfer_handoff(hwnd);
                                }
                            }
                            logger.warn(
                                "stage",
                                format!("台前窗口 hwnd={hwnd} 跨屏移动失败，已保留原归属"),
                            );
                        }
                    } else {
                        logger.warn(
                            "stage",
                            format!("台前窗口 hwnd={hwnd} 不在任何打开驾驶舱的归属表中"),
                        );
                    }
                }
                AppAction::SetStageFocusHeroGeometry {
                    portrait,
                    ratio,
                    locked,
                } => {
                    let ratio = if ratio.is_finite() {
                        ratio.clamp(0.0, 1.0)
                    } else {
                        0.0
                    };
                    let sw = &mut cfg_store.data.stage_wall;
                    if portrait {
                        sw.focus_hero_height_ratio = ratio;
                        sw.focus_hero_height_locked = locked;
                    } else {
                        sw.focus_hero_width_ratio = ratio;
                        sw.focus_hero_width_locked = locked;
                    }
                    queue_save_cfg(&bg, &cfg_store);
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    if settings.open {
                        settings.dirty = true;
                    }
                }
                AppAction::ResetStageFocusHeroSize => {
                    let sw = &mut cfg_store.data.stage_wall;
                    sw.focus_hero_width_ratio = 0.0;
                    sw.focus_hero_height_ratio = 0.0;
                    sw.focus_hero_width_locked = false;
                    sw.focus_hero_height_locked = false;
                    queue_save_cfg(&bg, &cfg_store);
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    if settings.open {
                        settings.dirty = true;
                    }
                }
                AppAction::StartColorPicker => {
                    overlays.open(ActiveOverlay::ColorPicker);
                }
                AppAction::StartScreenshot => {
                    overlays.close();
                    if let Err(error) = macdesk_win32::screenshot::start() {
                        logger.warn("screenshot", error);
                    }
                }
                AppAction::OpenFinder => bg.send(WorkerCommand::LaunchApp { mode: LaunchMode::WakeOrLaunch, path: "explorer.exe".into(), args: String::new(), monitor: launch_monitor }),
                AppAction::OpenDownloadsFolder => {
                    bg.send(WorkerCommand::LaunchApp { mode: LaunchMode::WakeOrLaunch, path: "explorer.exe".into(), args: "shell:Downloads".into(), monitor: launch_monitor });
                }
                AppAction::OpenRecycleBin => open_recycle_bin(),
                AppAction::EmptyRecycleBin => bg.send(WorkerCommand::EmptyRecycleBin),
                AppAction::LaunchPath(p) | AppAction::LaunchNewInstance(p) if qa_panel.as_deref() == Some("launchpad") => {
                    logger.info("qa", format!("Launchpad selection: {p}"));
                }
                AppAction::LaunchPath(ref p) | AppAction::LaunchNewInstance(ref p) => {
                    let mode = if matches!(act, AppAction::LaunchNewInstance(_)) {
                        LaunchMode::NewInstance
                    } else {
                        LaunchMode::WakeOrLaunch
                    };
                    let args = cfg_store.data.pins.iter()
                        .find(|pin| pin.path.eq_ignore_ascii_case(p))
                        .map(|pin| pin.args.clone()).unwrap_or_default();
                    bg.send(WorkerCommand::LaunchApp { mode, path: p.clone(), args, monitor: launch_monitor });
                }
                AppAction::ShowInFolder(p) => show_in_folder(&p),
                AppAction::OpenWechatAlert(pid) => {
                    actions.push(wechat_alert_action(pid, &snap));
                }
                AppAction::FocusWindow(h) => {
                    stop_dock_live_preview(
                        h,
                        &mut dock_live_previews,
                        &mut dock_live_attempted,
                        &bg,
                    );
                    // Issue #19: focusing a window costs 20-70ms (AttachThreadInput + foreground
                    // handoff). Running it inline dropped 4-12 frames at 180Hz — the "点击程序坞
                    // 图标会卡一会". Hand the whole carry+focus sequence to a worker and report the
                    // UIPI-blocked case back through `focus_blocked_tx`.
                    let tx = focus_blocked_tx.clone();
                    let log = logger.clone();
                    macdesk_win32::windows::focus_window_on_monitor_async(
                        h,
                        launch_monitor,
                        move |result| {
                            if result == macdesk_win32::windows::FocusResult::Blocked {
                                let _ = tx.send(());
                                log.warn(
                                "window",
                                "目标最小化窗口以管理员权限运行，Windows UIPI 拦截了非管理员恢复请求",
                            );
                            }
                        },
                    );
                }
                AppAction::MinimizeWindow(h) => {
                    stop_dock_live_preview(
                        h,
                        &mut dock_live_previews,
                        &mut dock_live_attempted,
                        &bg,
                    );
                    // Dock activation already decided minimise vs. follow-the-Dock restore.
                    // Once here, a minimise request must always minimise even when the window
                    // lives on another monitor (previously it was silently changed to focus).
                    minimize_window(h);
                }
                AppAction::MinimizeAllWindows(hwnds) => {
                    for h in hwnds {
                        minimize_window(h);
                    }
                }
                AppAction::CloseWindow(h) => {
                    stop_dock_live_preview(
                        h,
                        &mut dock_live_previews,
                        &mut dock_live_attempted,
                        &bg,
                    );
                    close_window(h);
                }
                AppAction::CloseAllWindows(hwnds) => {
                    for h in hwnds {
                        close_window(h);
                    }
                }
                AppAction::CycleAppWindow { hwnds, delta } => {
                    if !hwnds.is_empty() {
                        let cur_opt = hwnds
                            .iter()
                            .position(|&h| is_window_foreground(h))
                            .or_else(|| hwnds.iter().position(|&h| h == snap.active_hwnd));
                        let target = match cur_opt {
                            Some(cur) => {
                                let next =
                                    (cur as isize + delta as isize).rem_euclid(hwnds.len() as isize)
                                        as usize;
                                hwnds[next]
                            }
                            None => hwnds[0],
                        };
                        macdesk_win32::windows::focus_window_on_monitor_async(
                            target,
                            launch_monitor,
                            |_| {},
                        );
                    }
                }
                AppAction::PinFileToDock(p) => {
                    let exists = cfg_store
                        .data
                        .pins
                        .iter()
                        .any(|pin| pin.path.eq_ignore_ascii_case(&p));
                    if !exists {
                        let name = friendly_app_name(
                            &p,
                            Path::new(&p)
                                .file_stem()
                                .and_then(|s| s.to_str())
                                .unwrap_or("应用"),
                        );
                        cfg_store.data.pins.push(DockPin {
                            id: format!("pin-{}", chrono::Utc::now().timestamp_millis()),
                            name,
                            path: p.clone(),
                            args: String::new(),
                            custom_icon: String::new(),
                        });
                        bg.send(WorkerCommand::ExtractIcon(p));
                        let pin_keys: Vec<String> = cfg_store.data.pins.iter().map(|p| p.path.clone()).collect();
                        gpu.set_pinned_icon_keys(&pin_keys);
                        queue_save_cfg(&bg, &cfg_store);
                        mark_docks_dirty(&mut dock, &mut secondary_docks);
                        settings.dirty = true;
                    }
                }
                AppAction::UnpinDockItem(id) => {
                    cfg_store.data.pins.retain(|p| p.id != id);
                    let pin_keys: Vec<String> = cfg_store.data.pins.iter().map(|p| p.path.clone()).collect();
                    gpu.set_pinned_icon_keys(&pin_keys);
                    bg.send(WorkerCommand::SaveConfigDisk {
                        dir: cfg_store.data_dir().to_path_buf(),
                        cfg: Box::new(cfg_store.data.clone()),
                    });
                    mark_docks_dirty(&mut dock, &mut secondary_docks);
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::HideAppFromDock(exe_path) => {
                    let key = Path::new(&exe_path)
                        .file_stem()
                        .and_then(|s| s.to_str())
                        .map(|s| s.trim().to_ascii_lowercase())
                        .filter(|s| !s.is_empty())
                        .unwrap_or_else(|| exe_path.trim().to_ascii_lowercase());
                    if !key.is_empty()
                        && !cfg_store
                            .data
                            .dock
                            .hidden_apps
                            .iter()
                            .any(|x| x.eq_ignore_ascii_case(&key))
                    {
                        cfg_store.data.dock.hidden_apps.push(key);
                        bg.send(WorkerCommand::SaveConfigDisk {
                            dir: cfg_store.data_dir().to_path_buf(),
                            cfg: Box::new(cfg_store.data.clone()),
                        });
                        bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                        mark_docks_dirty(&mut dock, &mut secondary_docks);
                        if settings.open && !settings.minimized {
                            settings.dirty = true;
                        }
                    }
                }
                AppAction::UnhideAppFromDock(app) => {
                    cfg_store
                        .data
                        .dock
                        .hidden_apps
                        .retain(|x| !x.eq_ignore_ascii_case(&app));
                    bg.send(WorkerCommand::SaveConfigDisk {
                        dir: cfg_store.data_dir().to_path_buf(),
                        cfg: Box::new(cfg_store.data.clone()),
                    });
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    mark_docks_dirty(&mut dock, &mut secondary_docks);
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::MoveDockPin { uid, to_index } => {
                    let pins = &mut cfg_store.data.pins;
                    if let Some(from) = pins.iter().position(|p| p.id == uid) {
                        let to = to_index.min(pins.len().saturating_sub(1));
                        if from != to {
                            let item = pins.remove(from);
                            pins.insert(to, item);
                            mark_docks_dirty(&mut dock, &mut secondary_docks);
                            settings.dirty = true;
                        }
                    }
                }
                AppAction::RestoreRecommendedPins => {
                    // Run Start Menu & drive scan asynchronously off the UI thread!
                    bg.send(WorkerCommand::DiscoverRecommendedPins);
                }
                AppAction::ToggleAppCompatibility(path) => {
                    let path = macdesk_win32::icons::resolve_shortcut(&path)
                        .map(|shortcut| shortcut.target_path)
                        .filter(|path| !path.is_empty())
                        .unwrap_or(path);
                    toggle_native_app(&mut cfg_store.data.compatibility, &path);
                    queue_save_cfg(&bg, &cfg_store);
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    settings.dirty = true;
                    mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    popovers.close();
                }
                AppAction::ToggleDockAutoHide => {
                    let next_always = cfg_store.data.dock.hide_mode != "always";
                    cfg_store.data.dock.hide_mode = if next_always { "always".into() } else { "never".into() };
                    cfg_store.data.dock.auto_hide = next_always;
                    if smoke_test_secs.is_none() {
                        sync_appbars(
                            &cfg_store.data,
                            menubar.win.dpi_scale,
                            &own_hwnd_set,
                            true, snap.native_compatibility,
                        );
                        sync_taskbar_lift(&mut dock, &mut popovers);
                    }
                    queue_save_cfg(&bg, &cfg_store);
                    mark_docks_dirty(&mut dock, &mut secondary_docks);
                    settings.dirty = true;
                }
                AppAction::SeekMedia(pos) => {
                    if snap.media.seekable && !session_locked && !snap.shell_suspended() {
                        bg.send(WorkerCommand::SeekMedia(media_track(&snap.media), pos));
                    }
                }
                AppAction::MediaControl(c) => bg.send(WorkerCommand::MediaCmd(c)),
                AppAction::PickMediaLyrics => {
                    if snap.media.active && !snap.media.title.is_empty() {
                        bg.send(WorkerCommand::PickMediaLyrics(media_track(&snap.media)));
                    }
                }
                AppAction::LyricsAllowApp(app) => {
                    let app = app.trim().to_string();
                    if cfg_store.data.island.allow_lyrics_app(&app) {
                        queue_save_cfg(&bg, &cfg_store);
                        logger.debug("media", format!("已允许来源应用联网匹配歌词: {app}"));
                        lyrics_consent_offered = None;
                        island.mark_state_dirty();
                        settings.dirty = true;
                    }
                }
                AppAction::LyricsDenyApp(app) => {
                    let app = app.trim().to_string();
                    if cfg_store.data.island.deny_lyrics_app(&app) {
                        queue_save_cfg(&bg, &cfg_store);
                        logger.debug("media", format!("已拒绝来源应用联网匹配歌词: {app}"));
                        lyrics_consent_offered = None;
                        lyrics_lookup_in_flight = None;
                        island.cancel_lyrics_lookup();
                        island.mark_state_dirty();
                        settings.dirty = true;
                    }
                }
                AppAction::LyricsForgetApp(app) => {
                    let app = app.trim().to_string();
                    if cfg_store.data.island.forget_lyrics_app(&app) {
                        queue_save_cfg(&bg, &cfg_store);
                        lyrics_consent_offered = None;
                        island.mark_state_dirty();
                        settings.dirty = true;
                    }
                }
                AppAction::SetMasterVolume(v) => {
                    snap.audio.volume = v;
                    if v > 0 {
                        snap.audio.muted = false;
                    }
                    vol_override_until = Some(Instant::now() + Duration::from_millis(900));
                    popovers.dirty = true;
                    bg.send(WorkerCommand::SetVolume(v));
                }
                AppAction::StepMasterVolume(d) => bg.send(WorkerCommand::StepVolume(d)),
                AppAction::ToggleMasterMute => {
                    snap.audio.muted = !snap.audio.muted;
                    vol_override_until = Some(Instant::now() + Duration::from_millis(900));
                    popovers.dirty = true;
                    bg.send(WorkerCommand::ToggleMute);
                }
                AppAction::SetAudioDevice(id) => {
                    logger.debug("audio", format!("切换音频输出设备: {id}"));
                    let mut chosen_name = String::new();
                    for d in &mut snap.audio.devices {
                        d.is_default = d.id == id;
                        if d.is_default {
                            chosen_name = d.name.clone();
                        }
                    }
                    snap.audio.default_id = id.clone();
                    if !chosen_name.is_empty() {
                        snap.audio.device_name = chosen_name.clone();
                    }
                    audio_dev_override = Some((
                        id.clone(),
                        chosen_name,
                        Instant::now() + Duration::from_millis(1200),
                    ));
                    popovers.dirty = true;
                    bg.send(WorkerCommand::SetAudioDevice(id));
                }
                AppAction::SetAppVolume { key, volume } => {
                    let mut next_muted = false;
                    if let Some(sess) = snap.audio.sessions.iter_mut().find(|s| s.key == key) {
                        sess.volume = volume;
                        if volume > 0 {
                            sess.muted = false;
                        }
                        next_muted = sess.muted;
                    }
                    app_vol_overrides.insert(
                        key.clone(),
                        (
                            volume,
                            next_muted,
                            Instant::now() + Duration::from_millis(1200),
                        ),
                    );
                    popovers.dirty = true;
                    bg.send(WorkerCommand::SetAppVolume(key, volume));
                }
                AppAction::ToggleAppMute { key, muted } => {
                    let mut cur_vol = 100;
                    if let Some(sess) = snap.audio.sessions.iter_mut().find(|s| s.key == key) {
                        sess.muted = muted;
                        cur_vol = sess.volume;
                    }
                    app_vol_overrides.insert(
                        key.clone(),
                        (
                            cur_vol,
                            muted,
                            Instant::now() + Duration::from_millis(1200),
                        ),
                    );
                    popovers.dirty = true;
                    bg.send(WorkerCommand::SetAppMute(key, muted));
                }
                AppAction::SetBrightness(b) => {
                    snap.stats.brightness = b as i32;
                    bri_override_until = Some(Instant::now() + Duration::from_millis(1200));
                    popovers.dirty = true;
                    bg.send(WorkerCommand::SetBrightness(b));
                }
                AppAction::ToggleDarkMode => {
                    // Default startup (`theme == "auto"`) still automatically follows the user's
                    // Windows Dark/Light mode. Clicking the quick toggle in Control Center / Island
                    // flips MacDesk's own theme directly in <1ms with ZERO Windows Registry/Explorer hitch!
                    let cur_dark = match cfg_store.data.theme.as_str() {
                        "dark" => true,
                        "light" => false,
                        _ => snap.dark_mode_os,
                    };
                    let next = !cur_dark;
                    cfg_store.data.theme = if next { "dark" } else { "light" }.into();
                    bg.send(WorkerCommand::SaveConfigDisk {
                        dir: cfg_store.data_dir().to_path_buf(),
                        cfg: Box::new(cfg_store.data.clone()),
                    });
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    menubar.sync_hide_target(&cfg_store.data, &snap, popovers.is_top_popover_open());
                    dock.sync_hide_target(&cfg_store.data, &cfg_store.data.dock, &snap);
                    menubar.dirty = true;
                    mark_docks_dirty(&mut dock, &mut secondary_docks);
                    island.mark_state_dirty();
                    if cfg_store.data.widgets.enabled {
                        widgets.mark_all_dirty();
                    }
                    if !popovers.active.is_none() {
                        popovers.dirty = true;
                    }
                    if overlays.active != ActiveOverlay::None {
                        overlays.dirty = true;
                    }
                    if widget_gallery.open {
                        widget_gallery.dirty = true;
                    }
                    mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::SetThemeMode(m) => {
                    cfg_store.data.theme = m;
                    bg.send(WorkerCommand::SaveConfigDisk {
                        dir: cfg_store.data_dir().to_path_buf(),
                        cfg: Box::new(cfg_store.data.clone()),
                    });
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    menubar.sync_hide_target(&cfg_store.data, &snap, popovers.is_top_popover_open());
                    dock.sync_hide_target(&cfg_store.data, &cfg_store.data.dock, &snap);
                    menubar.dirty = true;
                    mark_docks_dirty(&mut dock, &mut secondary_docks);
                    island.mark_state_dirty();
                    if cfg_store.data.widgets.enabled {
                        widgets.mark_all_dirty();
                    }
                    if !popovers.active.is_none() {
                        popovers.dirty = true;
                    }
                    if overlays.active != ActiveOverlay::None {
                        overlays.dirty = true;
                    }
                    if widget_gallery.open {
                        widget_gallery.dirty = true;
                    }
                    mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::ToggleGlassStyle => {
                    let next_style = GlassStyle::from_config_str(&cfg_store.data.glass_style).next();
                    cfg_store.data.glass_style = next_style.as_config_str().into();
                    bg.send(WorkerCommand::SaveConfigDisk {
                        dir: cfg_store.data_dir().to_path_buf(),
                        cfg: Box::new(cfg_store.data.clone()),
                    });
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    menubar.sync_hide_target(&cfg_store.data, &snap, popovers.is_top_popover_open());
                    dock.sync_hide_target(&cfg_store.data, &cfg_store.data.dock, &snap);
                    menubar.dirty = true;
                    mark_docks_dirty(&mut dock, &mut secondary_docks);
                    island.mark_state_dirty();
                    if cfg_store.data.widgets.enabled {
                        widgets.mark_all_dirty();
                    }
                    if !popovers.active.is_none() {
                        popovers.dirty = true;
                    }
                    if overlays.active != ActiveOverlay::None {
                        overlays.dirty = true;
                    }
                    if widget_gallery.open {
                        widget_gallery.dirty = true;
                    }
                    mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::SetGlassBlur(blur_pct) => {
                    cfg_store.data.glass_blur = blur_pct.min(100);
                    backdrop_due_at = Some(Instant::now() + BACKDROP_SETTLE_DELAY);
                    menubar.dirty = true;
                    mark_docks_dirty(&mut dock, &mut secondary_docks);
                    island.mark_state_dirty();
                    if cfg_store.data.widgets.enabled {
                        widgets.mark_all_dirty();
                    }
                    if !popovers.active.is_none() {
                        popovers.dirty = true;
                    }
                    if overlays.active != ActiveOverlay::None {
                        overlays.dirty = true;
                    }
                    if widget_gallery.open {
                        widget_gallery.dirty = true;
                    }
                    mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::SetGlassOpacity(op_pct) => {
                    cfg_store.data.glass_opacity = op_pct.clamp(20, 100);
                    menubar.dirty = true;
                    mark_docks_dirty(&mut dock, &mut secondary_docks);
                    island.mark_state_dirty();
                    if cfg_store.data.widgets.enabled {
                        widgets.mark_all_dirty();
                    }
                    if !popovers.active.is_none() {
                        popovers.dirty = true;
                    }
                    if overlays.active != ActiveOverlay::None {
                        overlays.dirty = true;
                    }
                    if widget_gallery.open {
                        widget_gallery.dirty = true;
                    }
                    mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::RestartAsAdmin => {
                    logger.info("auth", "用户请求以管理员身份重启 MacDesk");
                    if !snap.update.installing && !is_test_run && !desktop_test
                        && relaunch_as_admin("--relaunch --settings") {
                        break 'main;
                    }
                }
                AppAction::ToggleNightShift => {
                    cfg_store.data.night_shift.enabled = !cfg_store.data.night_shift.enabled;
                    set_night_shift(
                        cfg_store.data.night_shift.enabled,
                        cfg_store.data.night_shift.warmth,
                    );
                    if let Some(ref g) = guard {
                        g.set_gamma_dirty(cfg_store.data.night_shift.enabled);
                    }
                    queue_save_cfg(&bg, &cfg_store);
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    popovers.dirty = true;
                    settings.dirty = true;
                }
                AppAction::SetNightShiftWarmth(w) => {
                    cfg_store.data.night_shift.warmth = w;
                    if cfg_store.data.night_shift.enabled {
                        set_night_shift(true, w);
                        if let Some(ref g) = guard {
                            g.set_gamma_dirty(true);
                        }
                    }
                    settings.dirty = true;
                }
                AppAction::ToggleKeepAwake => {
                    keep_awake = !keep_awake;
                    set_keep_awake(keep_awake);
                    snap.keep_awake = keep_awake;
                    island.mark_state_dirty();
                    popovers.dirty = true;
                }
                AppAction::ToggleDnd => {
                    cfg_store.data.notifications.dnd = !cfg_store.data.notifications.dnd;
                    queue_save_cfg(&bg, &cfg_store);
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    island.mark_state_dirty();
                    popovers.dirty = true;
                    settings.dirty = true;
                }
                AppAction::ToggleDesktopIcons => {
                    snap.desktop_icons_visible = !snap.desktop_icons_visible;
                    bg.send(WorkerCommand::ToggleDesktopIcons);
                }
                AppAction::SetTaskbarMode(mode) => {
                    logger.debug("taskbar", format!("切换任务栏模式 -> {mode}"));
                    let prev_mode = cfg_store.data.taskbar.mode.clone();
                    temp_taskbar_visible = false;
                    cfg_store.data.taskbar.mode = mode.clone();
                    // Only clear Windows OS auto-hide if the user explicitly switched AWAY from
                    // MacDesk's "autohide" mode to "normal"; otherwise preserve OS auto-hide & resync Explorer!
                    let explicit_disable_autohide = mode == "normal" && prev_mode == "autohide";
                    if !is_test_run && !snap.native_compatibility {
                        set_taskbar_mode_explicit(&mode, explicit_disable_autohide);
                    }
                    pre_compat_taskbar_visible = false;
                    refresh_secondary_docks = true;
                    if smoke_test_secs.is_none() {
                        sync_appbars(
                            &cfg_store.data,
                            menubar.win.dpi_scale,
                            &own_hwnd_set,
                            true, snap.native_compatibility,
                        );
                        sync_taskbar_lift(&mut dock, &mut popovers);
                    }
                    bg.send(WorkerCommand::SaveConfigDisk {
                        dir: cfg_store.data_dir().to_path_buf(),
                        cfg: Box::new(cfg_store.data.clone()),
                    });
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    if !popovers.active.is_none() {
                        popovers.dirty = true;
                    }
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::ToggleTaskbarTemp => {
                    if !is_test_run && !snap.native_compatibility {
                        temp_taskbar_visible = !temp_taskbar_visible;
                        set_taskbar_mode(primary_taskbar_mode(&cfg_store.data, temp_taskbar_visible, has_secondary_display));
                        sync_taskbar_lift(&mut dock, &mut popovers);
                    }
                }
                AppAction::ShowDesktop => show_desktop(),
                AppAction::SnapWindow(layout) => snap_foreground_window(layout),
                AppAction::PinActiveTop => {
                    let _ = toggle_pin_top(0);
                }
                AppAction::PowerAction(act) => power_action(act),
                AppAction::LaunchSystemTool(tool) => {
                    if let Some(path) = macdesk_win32::util::system_tool_target(tool) {
                        bg.send(WorkerCommand::LaunchApp { mode: LaunchMode::WakeOrLaunch, path, args: String::new(), monitor: None });
                    }
                }
                AppAction::IslandTimerToggle => {
                    island.timer_running = !island.timer_running;
                    island.mark_state_dirty();
                }
                AppAction::IslandTimerReset(sec) => {
                    island.timer_running = false;
                    island.timer_total_sec = sec;
                    island.timer_remaining_sec = sec;
                    island.mark_state_dirty();
                }
                AppAction::IslandShelfAdd(paths) => {
                    for p in paths {
                        if !island.shelf_files.contains(&p) {
                            island.shelf_files.push(p);
                        }
                    }
                    island.mark_state_dirty();
                }
                AppAction::IslandShelfDragOut(path) => {
                    let _ = start_file_drag_out(vec![path]);
                }
                AppAction::IslandShelfRemove(idx) => {
                    if idx < island.shelf_files.len() {
                        island.shelf_files.remove(idx);
                        island.mark_state_dirty();
                    }
                }
                AppAction::IslandShelfClear => {
                    island.shelf_files.clear();
                    island.mark_state_dirty();
                }
                AppAction::CopyText(txt) => copy_text_to_clipboard(&txt),
                AppAction::CopySubtitleApiInfo => match subtitle_api.endpoint() {
                    Some(base_url) => {
                        let info = serde_json::json!({
                            "baseUrl": base_url,
                            "token": cfg_store.data.subtitle_api.token.trim(),
                        });
                        let text = serde_json::to_string_pretty(&info).unwrap_or_default();
                        copy_text_to_clipboard(&text);
                        overlays.open(ActiveOverlay::Notice {
                            title: "已复制字幕接口连接信息".into(),
                            subtitle: "包含 baseUrl 与 token；其他软件可从剪贴板读取".into(),
                            expires_at: Instant::now() + Duration::from_secs(4),
                        });
                    }
                    None => overlays.open(ActiveOverlay::Notice {
                        title: "字幕接口未运行".into(),
                        subtitle: "请确认已启用本机字幕接口，并检查端口占用或运行日志".into(),
                        expires_at: Instant::now() + Duration::from_secs(4),
                    }),
                },
                AppAction::NotifDismiss(id) => {
                    local_dismissed_notifs.insert(id);
                    snap.notifications.retain(|n| n.id != id);
                    bg.send(WorkerCommand::DismissNotif(id));
                    menubar.dirty = true;
                    island.mark_state_dirty();
                    popovers.dirty = true;
                }
                AppAction::NotifClearAll => {
                    let max_id = snap
                        .notifications
                        .iter()
                        .map(|n| n.id)
                        .max()
                        .unwrap_or(local_cleared_notif_id);
                    if max_id > local_cleared_notif_id {
                        local_cleared_notif_id = max_id;
                    }
                    for n in &snap.notifications {
                        local_dismissed_notifs.insert(n.id);
                    }
                    snap.notifications.clear();
                    bg.send(WorkerCommand::ClearAllNotifs(local_cleared_notif_id));
                    menubar.dirty = true;
                    island.mark_state_dirty();
                    popovers.dirty = true;
                }
                AppAction::ToggleAiShowUsedPct => {
                    cfg_store.data.ai_quota.show_used_pct = !cfg_store.data.ai_quota.show_used_pct;
                    bg.send(WorkerCommand::SaveConfigDisk {
                        dir: cfg_store.data_dir().to_path_buf(),
                        cfg: Box::new(cfg_store.data.clone()),
                    });
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    bg.send(WorkerCommand::RefreshNow);
                    menubar.dirty = true;
                    popovers.dirty = true;
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::OpenAiDisplaySettings => {
                    popovers.close();
                    settings.open_tab(11);
                }
                AppAction::AiProviderDisplay { id, command } => {
                    let ai = &mut cfg_store.data.ai_quota;
                    match command {
                        "visible" => {
                            if ai.hidden_providers.contains(&id) { ai.hidden_providers.retain(|p| p != &id); }
                            else { ai.hidden_providers.push(id); }
                        }
                        "primary" => { ai.hidden_providers.retain(|p| p != &id); ai.primary_provider = id; }
                        "up" | "down" => {
                            let mut order: Vec<String> = snap.ai_quota.all_providers.iter().map(|p| p.id.clone()).collect();
                            if let Some(index) = order.iter().position(|p| p == &id) {
                                let next = if command == "up" { index.saturating_sub(1) } else { (index + 1).min(order.len().saturating_sub(1)) };
                                order.swap(index, next);
                                for old in &ai.provider_order { if !order.contains(old) { order.push(old.clone()); } }
                                ai.provider_order = order;
                            }
                        }
                        "reset" => { ai.provider_order.clear(); ai.hidden_providers.clear(); ai.primary_provider.clear(); ai.compact_mode = "full".into(); }
                        _ => {}
                    }
                    queue_save_cfg(&bg, &cfg_store);
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    snap.ai_quota = merge_ai_quota_providers(&cfg_store.data.ai_quota,
                        latest_local_ai_providers.clone(), latest_relay_providers.clone());
                    menubar.dirty = true;
                    island.mark_state_dirty();
                    widgets.mark_all_dirty();
                    settings.dirty = true;
                    popovers.dirty = true;
                }
                AppAction::OpenRelayEditor(id_opt) => {
                    let existing = id_opt.as_deref().and_then(|id| {
                        cfg_store.data.ai_quota.relays.iter().find(|r| r.id == id).cloned()
                    });
                    overlays.open_relay_editor(existing.as_ref());
                }
                AppAction::SaveRelayConfig {
                    id,
                    name,
                    base_url,
                    api_key,
                } => {
                    let norm_url = macdesk_win32::ai_relay::normalize_relay_origin(&base_url);
                    if let Some(eid) = id {
                        if let Some(r) = cfg_store.data.ai_quota.relays.iter_mut().find(|r| r.id == eid) {
                            r.name = name;
                            r.base_url = norm_url;
                            r.api_key = api_key;
                            r.enabled = true;
                        }
                    } else {
                        cfg_store.data.ai_quota.relays.push(AiRelayConfig {
                            id: format!("relay-{}", chrono::Utc::now().timestamp_millis()),
                            name,
                            base_url: norm_url,
                            api_key,
                            enabled: true,
                        });
                    }
                    bg.send(WorkerCommand::SaveConfigDisk {
                        dir: cfg_store.data_dir().to_path_buf(),
                        cfg: Box::new(cfg_store.data.clone()),
                    });
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    bg.send(WorkerCommand::RefreshRelays);
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::ToggleRelayEnabled(id) => {
                    if let Some(r) = cfg_store.data.ai_quota.relays.iter_mut().find(|r| r.id == id) {
                        r.enabled = !r.enabled;
                    }
                    bg.send(WorkerCommand::SaveConfigDisk {
                        dir: cfg_store.data_dir().to_path_buf(),
                        cfg: Box::new(cfg_store.data.clone()),
                    });
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    bg.send(WorkerCommand::RefreshRelays);
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::DeleteRelayConfig(id) => {
                    cfg_store.data.ai_quota.relays.retain(|r| r.id != id);
                    bg.send(WorkerCommand::SaveConfigDisk {
                        dir: cfg_store.data_dir().to_path_buf(),
                        cfg: Box::new(cfg_store.data.clone()),
                    });
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    bg.send(WorkerCommand::RefreshRelays);
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::AutoDiscoverRelays => {
                    bg.send(WorkerCommand::AutoDiscoverRelays);
                }
                AppAction::OpenUrl(url) => {
                    logger.info("link", format!("打开外部链接: {url}"));
                    shell_open(&url, "");
                }
                AppAction::CheckUpdate => {
                    if update_flow.begin_check() {
                        let command = WorkerCommand::CheckUpdate {
                            current_version: env!("CARGO_PKG_VERSION").to_string(),
                        };
                        if bg.cmd_tx.send(command).is_err() {
                            let failure = UpdateStatus {
                                current_version: update_flow.status().current_version.clone(),
                                status_text: "检查更新失败".into(),
                                error: "后台服务已停止".into(),
                                ..Default::default()
                            };
                            update_checks.completed(Instant::now(), &failure);
                            let effects = update_flow.checked(failure, false);
                            run_update_effects(
                                effects, &mut update_flow, &bg, &logger, &mut overlays,
                                &mut cfg_store,
                            );
                        }
                        snap.update = update_flow.status().clone();
                        settings.dirty = true;
                    }
                }
                AppAction::InstallUpdate | AppAction::DeferUpdate | AppAction::DownloadUpdate => {
                    let effects = match act {
                        AppAction::InstallUpdate => {
                            let blocker = if is_test_run || desktop_test {
                                Some("测试运行禁止覆盖程序".into())
                            } else {
                                update_install_blocker()
                            };
                            update_flow.install(blocker.as_deref())
                        }
                        AppAction::DeferUpdate if auto_check => {
                            update_flow.defer(Instant::now(), chrono::Utc::now().timestamp_millis())
                        }
                        AppAction::DeferUpdate => Vec::new(),
                        AppAction::DownloadUpdate => update_flow.download_for_user(),
                        _ => unreachable!(),
                    };
                    run_update_effects(
                        effects, &mut update_flow, &bg, &logger, &mut overlays,
                        &mut cfg_store,
                    );
                    snap.update = update_flow.status().clone();
                    settings.dirty = true;
                }
                AppAction::OpenLogFolder => {
                    let dir = logger.log_dir().to_string_lossy().to_string();
                    open_explorer(Some(&dir));
                }
                AppAction::ClearLogs => {
                    logger.clear();
                    snap.recent_logs = logger.read_tail_lines(120);
                    snap.log_file_size_kb = logger.file_size_kb();
                    settings.dirty = true;
                }
                AppAction::CopyDiagnosticReport => {
                    let tel = query_self_telemetry();
                    let lines = logger.read_tail_lines(80).join("\n");
                    let report = format!(
                        "MacDesk Native v{}\nGitHub: {}\nRenderer: {}\nPrivateCommit: {:.1} MB | WorkingSet: {:.1} MB | PageFaults: {}\nIO Read: {:.2} MB | IO Write: {:.2} MB | OtherIO: {}\nWindows: {} | Tray: {} | Catalog: {}\nLogFile: {}\n--- Recent Logs ---\n{}",
                        env!("CARGO_PKG_VERSION"),
                        GITHUB_URL,
                        gpu.renderer_name,
                        tel.private_commit_mb,
                        tel.working_set_mb,
                        tel.page_faults,
                        tel.io_read_bytes as f64 / (1024.0 * 1024.0),
                        tel.io_write_bytes as f64 / (1024.0 * 1024.0),
                        tel.other_io_ops,
                        snap.windows.len(),
                        snap.tray_items.len(),
                        snap.catalog.len(),
                        snap.log_file_path,
                        lines
                    );
                    copy_text_to_clipboard(&report);
                    logger.info("log", "已复制诊断报告到剪贴板");
                    snap.recent_logs = logger.read_tail_lines(120);
                    settings.dirty = true;
                }
                AppAction::OpenConfigFolder => {
                    let dir = cfg_store.data_dir().to_string_lossy().to_string();
                    open_explorer(Some(&dir));
                }
                AppAction::CopyConfigJson => {
                    match serde_json::to_value(&cfg_store.data) {
                        Ok(mut value) => {
                            redact_config_secrets(&mut value);
                            match serde_json::to_string_pretty(&value) {
                                Ok(json) => {
                                    copy_text_to_clipboard(&json);
                                    logger.info("config", "已复制安全配置 JSON 到剪贴板（密钥已隐藏）");
                                    snap.recent_logs = logger.read_tail_lines(120);
                                    snap.log_file_size_kb = logger.file_size_kb();
                                }
                                Err(err) => logger.error("config", format!("复制配置失败：{err}")),
                            }
                        }
                        Err(err) => logger.error("config", format!("复制配置失败：{err}")),
                    }
                    settings.dirty = true;
                }
                AppAction::RestoreConfigBackup => {
                    let backup = cfg_store.data_dir().join("config.json.bak");
                    match std::fs::read(&backup)
                        .ok()
                        .and_then(|raw| serde_json::from_slice::<MacDeskConfig>(&raw).ok())
                    {
                        Some(restored) => {
                            cfg_store.data = restored;
                            // SaveConfig rotates the current file into the backup
                            // before writing the restored data, so this operation
                            // remains reversible with one more click.
                            actions.push(AppAction::SaveConfig);
                            logger.info("config", "已恢复上一版配置，正在同步桌面组件");
                            snap.recent_logs = logger.read_tail_lines(120);
                            snap.log_file_size_kb = logger.file_size_kb();
                            settings.dirty = true;
                        }
                        None => {
                            logger.warn("config", "未找到可用的 config.json.bak");
                            snap.recent_logs = logger.read_tail_lines(120);
                            snap.log_file_size_kb = logger.file_size_kb();
                            settings.dirty = true;
                        }
                    }
                }
                AppAction::ToggleDebugLogging => {
                    cfg_store.data.logging.debug = !cfg_store.data.logging.debug;
                    logger.set_debug(cfg_store.data.logging.debug);
                    logger.info(
                        "log",
                        format!(
                            "Debug 详细日志已{}",
                            if cfg_store.data.logging.debug { "开启" } else { "关闭" }
                        ),
                    );
                    queue_save_cfg(&bg, &cfg_store);
                    bg.send(WorkerCommand::LoadLogs);
                    settings.dirty = true;
                }
                AppAction::OsSettingChanged => {
                    if !is_test_run {
                        work_area_recheck_at.get_or_insert(Instant::now() + Duration::from_millis(120));
                    }
                    let should_refresh = last_os_env_refresh
                        .is_none_or(|t| t.elapsed() >= Duration::from_millis(250));
                    if should_refresh {
                        last_os_env_refresh = Some(Instant::now());
                        bg.send(WorkerCommand::RefreshOsEnv);
                    }
                }
                AppAction::DisplayMetricsChanged => {
                    refresh_secondary_docks = true;
                    if !is_test_run {
                        work_area_recheck_at.get_or_insert(Instant::now() + Duration::from_millis(120));
                    }
                    // Live 4K / High-DPI / Resolution hot-reflow (e.g. switching 150% <-> 200%
                    // DPI, hot-plugging a 4K display, or returning from a 1080p fullscreen game!).
                    // Deduplicate duplicate OS WM_DISPLAYCHANGE broadcasts when metrics didn't change!
                    let (new_mon, _) = get_primary_monitor_rects();
                    mon_rect = new_mon;
                    let next_w = new_mon.width().max(1280);
                    let next_h = new_mon.height().max(720);
                    menubar.win.refresh_dpi_scale();
                    let new_dpi = menubar.win.dpi_scale.max(0.5);
                    let next_metrics = (next_w, next_h, (new_dpi * 100.0).round() as i32);
                    if next_metrics == last_display_metrics {
                        continue;
                    }
                    last_display_metrics = next_metrics;
                    screen_w = next_w;
                    screen_h = next_h;
                    menubar.update_screen_metrics(screen_w, screen_h);
                    gpu.set_screen_logical_size(
                        screen_w as f32 / new_dpi,
                        screen_h as f32 / new_dpi,
                    );
                    bg.set_dpi_scale(new_dpi);
                    dock.update_monitor_rect(new_mon);
                    island.update_screen_metrics(screen_w);
                    popovers.update_screen_metrics(screen_w, screen_h);
                    overlays.update_screen_metrics(screen_w, screen_h);
                    stage_wall.update_screen_metrics(screen_w, screen_h);
                    widget_gallery.update_screen_metrics(screen_w, screen_h);
                    settings.update_screen_metrics();
                    if !is_test_run {
                        sync_appbars(&cfg_store.data, new_dpi, &own_hwnd_set, false, snap.native_compatibility);
                        sync_taskbar_lift(&mut dock, &mut popovers);
                    }
                    bg.send(WorkerCommand::ClearDdcCache);
                    bg.send(WorkerCommand::RefreshOsEnv);
                    logger.info(
                        "display",
                        format!("显示器/DPI 热重排: {}x{} @ {:.0}%", screen_w, screen_h, new_dpi * 100.0),
                    );
                }
                AppAction::ExplorerRestarted => {
                    refresh_secondary_docks = true;
                    // A re-parented live wallpaper window dies together with Explorer's desktop
                    // host, so bring it back once the new shell is ready.
                    {
                        let lw = &cfg_store.data.live_wallpaper;
                        if lw.enabled && !lw.active_file.is_empty() && !is_test_run {
                            let path = lw.active_file.clone();
                            let fit = lw.fit.clone();
                            std::thread::spawn(move || {
                                let _ = macdesk_win32::live_wallpaper::apply_live_wallpaper(&path, &fit);
                            });
                        }
                    }
                    if !is_test_run {
                        work_area_recheck_at.get_or_insert(Instant::now() + Duration::from_millis(120));
                    }
                    logger.info("lifecycle", "检测到 Explorer 重启 (TaskbarCreated)，自动重建托盘与工作区");
                    if !is_test_run {
                        drop(own_tray.take());
                        own_tray = Some(OwnTrayIcon::add(
                            menubar.win.hwnd(),
                            WM_APP_TRAY,
                            "MacDesk Native (Rust 180Hz)",
                        ));
                        restart_osd_hook_for_explorer();
                        if snap.native_compatibility {
                            set_taskbar_guard_hidden(false);
                            set_taskbar_mode("normal");
                            restore_default_work_area(get_taskbar_auto_hide());
                        } else {
                            set_taskbar_mode(primary_taskbar_mode(&cfg_store.data, temp_taskbar_visible, has_secondary_display));
                            sync_appbars(&cfg_store.data, menubar.win.dpi_scale, &own_hwnd_set, true, snap.native_compatibility);
                        }
                        sync_taskbar_lift(&mut dock, &mut popovers);
                        if !cfg_store.data.tray.pinned_apps.is_empty() {
                            bg.send(WorkerCommand::LoadTray);
                        }
                    }
                }
                AppAction::SessionLocked(locked) => {
                    session_locked = locked;
                    island.set_locked(locked);
                    if locked && has_preview_textures {
                        gpu.clear_window_previews();
                        has_preview_textures = false;
                    }
                    if locked && stage_any_open(&stage_wall, &secondary_stage_walls) {
                        close_secondary_stage_walls(&mut secondary_stage_walls, &mut own_hwnd_set, &bg);
                        stage_wall.close();
                        reconcile_stage_primary_filter(&mut stage_wall, &secondary_stage_walls);
                    }
                    bg.set_session_locked(locked);
                    set_fullscreen_bypass(locked || snap.fullscreen_active);
                    first_cursor_sync |= !locked;
                    logger.debug("lifecycle", if locked { "系统已锁屏，暂停后台采样与输入监听" } else { "系统已解锁，恢复桌面服务" });
                    if !is_test_run {
                        raw_mouse::reconcile(menubar.win.hwnd(), session_locked, &snap, &stage_wall);
                        if !locked {
                            reset_hook_state();
                            if cfg_store.data.night_shift.enabled {
                                set_night_shift(true, cfg_store.data.night_shift.warmth);
                            }
                        }
                    }
                    if cfg_store.data.widgets.enabled || widgets.any_visible() {
                        widgets.dirty = true;
                    }
                }
                AppAction::PowerResume => {
                    if !is_test_run {
                        work_area_recheck_at.get_or_insert(Instant::now() + Duration::from_millis(120));
                        refresh_secondary_docks = true;
                    }
                    logger.info("lifecycle", "检测到系统休眠唤醒，恢复夜览色温与显示器缓存");
                    reset_hook_state();
                    if !is_test_run && cfg_store.data.night_shift.enabled {
                        set_night_shift(true, cfg_store.data.night_shift.warmth);
                    }
                    bg.send(WorkerCommand::ClearDdcCache);
                    bg.send(WorkerCommand::RefreshOsEnv);
                }
                AppAction::PowerStatusChanged => {
                    bg.send(WorkerCommand::RefreshNow);
                }
                AppAction::DevicesChanged => {
                    // Two-stage debounced refresh (+1.2s and +3.6s): Windows PnP / Bluetooth / 2.4G
                    // HID enumeration often finishes 2-3.5s after plug-in, so the follow-up scan
                    // catches slower devices immediately without waiting for the 30s background poll!
                    let now_dev = Instant::now();
                    devices_refresh_due = Some(now_dev + Duration::from_millis(1200));
                    devices_refresh_followup = Some(now_dev + Duration::from_millis(3600));
                }
                AppAction::RefreshPeripherals => {
                    bg.send(WorkerCommand::RefreshPeripherals);
                }
                AppAction::EndSession => {
                    logger.info("lifecycle", "收到 Windows 关机/注销通知 (WM_ENDSESSION)，立即恢复系统状态");
                    close_secondary_stage_walls(&mut secondary_stage_walls, &mut own_hwnd_set, &bg);
                    stage_wall.close();
                    if !is_test_run {
                        set_taskbar_guard_hidden(false);
                        set_secondary_taskbars_hidden(false);
                        suppress_win10_native_osd(false);
                        set_keep_awake(false);
                        if cfg_store.data.night_shift.enabled {
                            set_night_shift(false, 0);
                            set_gamma_brightness(100);
                        }
                        if cfg_store.data.taskbar.mode != "normal" || temp_taskbar_visible {
                            if let Some(orig) = &cfg_store.data.original {
                                let explicit_disable =
                                    !orig.taskbar_auto_hide && cfg_store.data.taskbar.mode == "autohide";
                                set_taskbar_mode_explicit(
                                    if orig.taskbar_auto_hide { "autohide" } else { "normal" },
                                    explicit_disable,
                                );
                                restore_default_work_area(orig.taskbar_auto_hide);
                            } else {
                                set_taskbar_mode_explicit("normal", false);
                                restore_default_work_area(get_taskbar_auto_hide());
                            }
                        } else {
                            restore_default_work_area(get_taskbar_auto_hide());
                        }
                    }
                    if let Some(ref mut g) = guard {
                        g.signal_clean_exit();
                    }
                    end_session_restored = true;
                    break 'main;
                }
                AppAction::SaveConfig => {
                    logger.debug("config", "保存配置并同步后台工作线程");
                    macdesk_win32::trayhook::set_enabled(cfg_store.data.tray.hook_enabled);
                    queue_save_cfg(&bg, &cfg_store);
                    snap.ai_quota = merge_ai_quota_providers(&cfg_store.data.ai_quota,
                        latest_local_ai_providers.clone(), latest_relay_providers.clone());
                    widgets.mark_all_dirty();
                    if cfg_store.data.icon_style == "win11" && !win11_icons_requested {
                        win11_icons_requested = true;
                        bg.send(WorkerCommand::ExtractWin11Icons(win11_icon_kinds()));
                    }
                    let cur_appbar_sig = (
                        cfg_store.data.menubar.enabled,
                        cfg_store.data.menubar.reserve,
                        cfg_store.data.menubar.hide_mode.clone(),
                        cfg_store.data.dock.enabled,
                        cfg_store.data.dock.reserve,
                        cfg_store.data.dock.hide_mode.clone(),
                        cfg_store.data.dock.icon_size.round() as i32,
                        cfg_store.data.dock.bottom_offset.round() as i32,
                        cfg_store.data.taskbar.mode.clone(),
                    );
                    if !is_test_run && cur_appbar_sig != last_appbar_sig {
                        last_appbar_sig = cur_appbar_sig;
                        sync_appbars(
                            &cfg_store.data,
                            menubar.win.dpi_scale,
                            &own_hwnd_set,
                            false, snap.native_compatibility,
                        );
                    }
                    let osd_changed = cfg_store.data.osd.replace_native != last_osd_replace;
                    let keys_changed = cfg_store.data.keys != last_keys_cfg;
                    if osd_changed {
                        last_osd_replace = cfg_store.data.osd.replace_native;
                        if cfg_store.data.osd.replace_native && !snap.native_compatibility && !is_test_run {
                            suppress_win10_native_osd(true);
                        }
                        bg.send(WorkerCommand::SuppressOsd(
                            cfg_store.data.osd.replace_native && !snap.native_compatibility,
                        ));
                    }
                    if osd_changed || keys_changed {
                        last_keys_cfg = cfg_store.data.keys.clone();
                        configure_hotkeys(cfg_store.data.osd.replace_native, &cfg_store.data.keys);
                    }
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    for bar in &mut secondary_menubars {
                        bar.sync_hide_target(&cfg_store.data, &snap, popovers.is_top_popover_open() && popovers.dock_monitor() == bar.monitor_rect());
                    }
                    menubar.sync_hide_target(&cfg_store.data, &snap, popovers.is_top_popover_open());
                    dock.sync_hide_target(&cfg_store.data, &cfg_store.data.dock, &snap);
                    menubar.dirty = true;
                    mark_docks_dirty(&mut dock, &mut secondary_docks);
                    island.mark_state_dirty();
                    if cfg_store.data.widgets.enabled || widgets.any_visible() {
                        widgets.mark_all_dirty();
                    }
                    if !popovers.active.is_none() {
                        popovers.dirty = true;
                    }
                    if overlays.active != ActiveOverlay::None {
                        overlays.dirty = true;
                    }
                    if widget_gallery.open {
                        widget_gallery.dirty = true;
                    }
                    if stage_any_open(&stage_wall, &secondary_stage_walls) {
                        mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                        // Chain launch is an explicit startup decision, not a live binding:
                        // changing this option never pops a closed cockpit back open.
                        reconcile_stage_primary_filter(&mut stage_wall, &secondary_stage_walls);
                    }
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::RestoreWindowsDefaults => {
                    // CRITICAL on Win11: disable taskbar-hide SetWinEventHook BEFORE showing Shell_TrayWnd!
                    set_taskbar_guard_hidden(false);
                    set_secondary_taskbars_hidden(false);
                    temp_taskbar_visible = false;
                    pre_compat_taskbar_visible = false;
                    suppress_win10_native_osd(false);
                    if let Some(orig) = &cfg_store.data.original {
                        restore_original_system_state(orig);
                    } else {
                        set_taskbar_mode_explicit("normal", false);
                        restore_default_work_area(get_taskbar_auto_hide());
                        set_gamma_brightness(100);
                        set_night_shift(false, 0);
                    }
                    cfg_store.data.taskbar.mode = "normal".into();
                    cfg_store.data.taskbar.secondary_mode = SecondaryTaskbarMode::Show;
                    cfg_store.data.night_shift.enabled = false;
                    if !is_test_run {
                        sync_taskbar_lift(&mut dock, &mut popovers);
                    }
                    if let Some(ref g) = guard {
                        g.set_gamma_dirty(false);
                    }
                    last_appbar_sig = (
                        cfg_store.data.menubar.enabled,
                        cfg_store.data.menubar.reserve,
                        cfg_store.data.menubar.hide_mode.clone(),
                        cfg_store.data.dock.enabled,
                        cfg_store.data.dock.reserve,
                        cfg_store.data.dock.hide_mode.clone(),
                        cfg_store.data.dock.icon_size.round() as i32,
                        cfg_store.data.dock.bottom_offset.round() as i32,
                        cfg_store.data.taskbar.mode.clone(),
                    );
                    queue_save_cfg(&bg, &cfg_store);
                    bg.send(WorkerCommand::UpdateConfig(Box::new(cfg_store.data.clone())));
                    if !popovers.active.is_none() {
                        popovers.dirty = true;
                    }
                    if settings.open && !settings.minimized {
                        settings.dirty = true;
                    }
                }
                AppAction::RefreshAll => bg.send(WorkerCommand::RefreshNow),
                AppAction::Quit => break 'main,
            }
        }

        if previous_dock_config != cfg_store.data.dock {
            previous_dock_config.clone_from(&cfg_store.data.dock);
            secondary_config = previous_dock_config.for_secondary();
            for secondary in &mut secondary_docks {
                secondary.sync_hide_target(&cfg_store.data, &secondary_config, &snap);
                secondary.dirty = true;
            }
        }

        let wants_native =
            native_compatibility_app(&cfg_store.data.compatibility, &snap.active_exe_path)
                || (snap.native_compatibility
                    && cfg_store.data.compatibility.enabled
                    && native_system_surface(&snap.active_exe_path, &snap.active_class));
        if wants_native != snap.native_compatibility {
            snap.native_compatibility = wants_native;
            set_native_compatibility_bypass(wants_native);
            bg.set_fullscreen_active(snap.shell_suspended());
            popovers.close();
            overlays.close();
            if stage_any_open(&stage_wall, &secondary_stage_walls) {
                logger.info(
                    "stage",
                    format!("原生兼容状态变化 (wants_native={wants_native})，关闭台前驾驶舱"),
                );
                close_secondary_stage_walls(&mut secondary_stage_walls, &mut own_hwnd_set, &bg);
                stage_wall.close();
                reconcile_stage_primary_filter(&mut stage_wall, &secondary_stage_walls);
            }
            if !is_test_run {
                raw_mouse::reconcile(menubar.win.hwnd(), session_locked, &snap, &stage_wall);
            }
            if wants_native {
                widget_gallery.close();
                pre_compat_taskbar_visible = temp_taskbar_visible;
                temp_taskbar_visible = true;
                if !is_test_run {
                    set_taskbar_guard_hidden(false);
                    suppress_win10_native_osd(false);
                    set_taskbar_mode("normal");
                    restore_default_work_area(get_taskbar_auto_hide());
                }
            } else {
                temp_taskbar_visible = pre_compat_taskbar_visible;
                if !is_test_run {
                    set_taskbar_mode(primary_taskbar_mode(&cfg_store.data, temp_taskbar_visible, has_secondary_display));
                    suppress_win10_native_osd(cfg_store.data.osd.replace_native);
                    sync_appbars(
                        &cfg_store.data,
                        menubar.win.dpi_scale,
                        &own_hwnd_set,
                        false,
                        snap.native_compatibility,
                    );
                }
            }
            sync_taskbar_lift(&mut dock, &mut popovers);
            menubar.sync_hide_target(&cfg_store.data, &snap, false);
            dock.sync_hide_target(&cfg_store.data, &cfg_store.data.dock, &snap);
            for secondary in &mut secondary_docks {
                secondary.sync_hide_target(&cfg_store.data, &secondary_config, &snap);
            }
            menubar.dirty = true;
            mark_docks_dirty(&mut dock, &mut secondary_docks);
            island.mark_state_dirty();
            widgets.mark_all_dirty();
            first_cursor_sync = true;
            logger.info(
                "compatibility",
                format!(
                    "原生兼容模式{}: {}",
                    if wants_native { "启用" } else { "退出" },
                    snap.active_app_name
                ),
            );
        }

        let enable_secondary = !is_test_run && secondary_config.enabled;
        let enable_secondary_menubar = !is_test_run && cfg_store.data.menubar.secondary.enabled;
        let hide_secondary_taskbars = !snap.native_compatibility
            && if temp_taskbar_visible {
                cfg_store.data.taskbar.secondary_mode == SecondaryTaskbarMode::FollowPrimary
                    && primary_taskbar_mode(&cfg_store.data, true, has_secondary_display) == "hidden"
            } else {
                configured_secondary_taskbar_hidden(&cfg_store.data)
            };
        let taskbar_policy_changed = !is_test_run && applied_secondary_taskbar_hidden != Some(hide_secondary_taskbars);
        if !is_test_run && (taskbar_policy_changed || refresh_secondary_docks) {
            set_secondary_taskbars_hidden(hide_secondary_taskbars);
            applied_secondary_taskbar_hidden = Some(hide_secondary_taskbars);
        }
        let widgets_on_secondary = cfg_store.data.widgets.on_secondary_display;
        if refresh_secondary_docks || enable_secondary != secondary_enabled
            || enable_secondary_menubar != secondary_menubar_enabled || taskbar_policy_changed || widgets_on_secondary != previous_widgets_on_secondary
        {
            let topology_changed = refresh_secondary_docks || enable_secondary != secondary_enabled
                || enable_secondary_menubar != secondary_menubar_enabled;
            let monitors = secondary_monitor_rects(hide_secondary_taskbars, enable_secondary);
            has_secondary_display = !monitors.is_empty();
            if !secondary_stage_walls.is_empty() {
                let wall_monitors = secondary_stage_wall_monitors();
                close_disconnected_stage_walls(
                    &wall_monitors,
                    &mut secondary_stage_walls,
                    &mut own_hwnd_set,
                    &bg,
                );
                reconcile_stage_primary_filter(&mut stage_wall, &secondary_stage_walls);
                sync_stage_transfer_targets(&mut stage_wall, &mut secondary_stage_walls);
            }
            let widget_monitor = if widgets_on_secondary {
                monitors.first().map_or(mon_rect, |(rect, _)| *rect)
            } else {
                mon_rect
            };
            widgets.set_monitor(widget_monitor);
            previous_widgets_on_secondary = widgets_on_secondary;
            refresh_secondary_docks = false;
            secondary_enabled = enable_secondary;
            secondary_menubar_enabled = enable_secondary_menubar;
            if (topology_changed || taskbar_policy_changed) && popovers.dock_monitor().is_some() {
                popovers.close();
            }
            if topology_changed {
                let mut old_bars = std::mem::take(&mut secondary_menubars);
                if enable_secondary_menubar {
                    for &(monitor, _) in &monitors {
                        let mut bar = if let Some(index) = old_bars.iter().position(|bar| bar.monitor_rect() == Some(monitor)) {
                            old_bars.swap_remove(index)
                        } else {
                            match MenuBarView::new_for_monitor(monitor) {
                                Ok(bar) => {
                                    let hwnd = bar.win.hwnd_isize();
                                    own_hwnd_set.insert(hwnd);
                                    bg.register_own_hwnd(hwnd);
                                    bar
                                }
                                Err(err) => {
                                    logger.warn("display", format!("无法创建副屏顶栏: {err:#}"));
                                    continue;
                                }
                            }
                        };
                        bar.update_screen_metrics(monitor.width(), monitor.height());
                        bar.sync_hide_target(&cfg_store.data, &snap, false);
                        secondary_menubars.push(bar);
                    }
                }
                for bar in old_bars {
                    let hwnd = bar.win.hwnd_isize();
                    own_hwnd_set.remove(&hwnd);
                    bg.unregister_own_hwnd(hwnd);
                }
            }
            let mut old = std::mem::take(&mut secondary_docks);
            if enable_secondary {
                for (monitor, lift) in monitors {
                    let (result, created) = if let Some(index) = old.iter().position(|dock| dock.monitor_rect() == monitor) {
                        (Ok(old.swap_remove(index)), false)
                    } else {
                        (DockView::new_for_monitor(monitor, &secondary_config, true), true)
                    };
                    match result {
                        Ok(mut secondary) => {
                            secondary.update_monitor_rect(monitor);
                            secondary.set_taskbar_lift_px(lift);
                            secondary.sync_hide_target(&cfg_store.data, &secondary_config, &snap);
                            let hwnd = secondary.win.hwnd_isize();
                            if created {
                                own_hwnd_set.insert(hwnd);
                                bg.register_own_hwnd(hwnd);
                            }
                            secondary_docks.push(secondary);
                        }
                        Err(err) => logger.warn("dock", format!("无法创建副屏程序坞: {err:#}")),
                    }
                }
            }
            for secondary in old {
                own_hwnd_set.remove(&secondary.win.hwnd_isize());
                bg.unregister_own_hwnd(secondary.win.hwnd_isize());
            }
            first_cursor_sync = true;
        }

        // Advance spring animations. Never inject a huge wall-clock dt on the first frame
        // after event-driven sleep; use the configured cadence as that first step.
        let now = Instant::now();
        if launchpad_prewarm_at.is_some_and(|at| now >= at) {
            launchpad_prewarm_at = None;
            if overlays.active != ActiveOverlay::Launchpad {
                launchpad_prewarm_icons_pending = true;
                bg.send(WorkerCommand::LoadCatalog);
            }
        }
        let raw_dt = now.duration_since(last_frame);
        let fallback_dt = if woke_from_sleep {
            1.0 / 120.0
        } else {
            raw_dt.as_secs_f32().clamp(0.001, 0.05)
        };
        last_frame = now;
        // Each display owns its animation cadence: its own refresh rate, capped by its own
        // configured limit. The main loop may run faster for another display; a display only
        // ticks when its own deadline is due.
        let frame_caps: Vec<Option<u32>> = monitor_refreshes
            .iter()
            .map(|monitor| cfg_store.data.frame_rate_cap_for_display(&monitor.device))
            .collect();
        let frame_targets: Vec<Option<u32>> = monitor_refreshes
            .iter()
            .enumerate()
            .map(|(index, monitor)| monitor_target_fps(monitor.refresh_hz, frame_caps[index]))
            .collect();
        let mut tick_dts: Vec<Option<f32>> = Vec::with_capacity(monitor_refreshes.len());
        for index in 0..monitor_refreshes.len() {
            tick_dts.push(monitor_cadences[index].begin(
                now,
                frame_targets[index],
                woke_from_sleep,
            ));
        }
        let primary_monitor_index = monitor_refreshes
            .iter()
            .position(|monitor| monitor.rect == mon_rect);
        let primary_dt = match primary_monitor_index {
            Some(index) => tick_dts[index],
            None => Some(fallback_dt),
        };

        // Gate OS timezone clock lookup to <=5Hz (zero overhead during 180Hz animations / 1000Hz mouse sweeps)
        if now.duration_since(last_clock_poll) >= Duration::from_millis(200) {
            last_clock_poll = now;
            let dt_now = chrono::Local::now();
            clock_anchor_instant = now;
            clock_anchor_unix_ms = dt_now.timestamp_millis();
            let sec_now = dt_now.timestamp();
            if sec_now != last_clock_sec {
                let minute_changed = (sec_now / 60) != (last_clock_sec / 60);
                last_clock_sec = sec_now;
                if cfg_store.data.menubar.show_seconds || minute_changed {
                    menubar.dirty = true;
                }
                // Wide/large clock widgets paint a live `:SS` counter — repaint them on every tick,
                // otherwise the digits only move when a hover/drag event invalidates the slot.
                if cfg_store.data.widgets.enabled && widgets.clock_shows_seconds() {
                    widgets.mark_kind_dirty("clock");
                }
                if widget_gallery.open && widget_gallery.preview_shows_seconds() {
                    widget_gallery.dirty = true;
                }
                if minute_changed {
                    let has_time_widget = if cfg_store.data.widgets.items.is_empty() {
                        cfg_store.data.widgets.clock || cfg_store.data.widgets.calendar
                    } else {
                        cfg_store
                            .data
                            .widgets
                            .items
                            .iter()
                            .any(|w| matches!(w.kind.as_str(), "clock" | "calendar" | "countdown"))
                    };
                    if cfg_store.data.widgets.enabled && has_time_widget {
                        widgets.mark_kind_dirty("clock");
                        widgets.mark_kind_dirty("calendar");
                        widgets.mark_kind_dirty("countdown");
                    }
                    if minute_changed {
                        mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                    }
                }
            }
        }

        let media_widget_visible = !stage_wall.open
            && !session_locked
            && !snap.shell_suspended()
            && cfg_store.data.widgets.enabled
            && widgets.media_visible();
        let mut monitor_active_flags = vec![false; monitor_refreshes.len()];
        let mut unknown_active_monitors: Vec<ScreenRect> = Vec::new();
        if !stage_wall.open {
            dock.set_active_preview(if popovers.dock_monitor().is_none() {
                popovers.dock_preview_source_uid()
            } else {
                None
            });
            if let Some(dt) = primary_dt {
                let menu_anim = menubar.tick(
                    dt,
                    &cfg_store.data,
                    &snap,
                    popovers.is_top_popover_open() && popovers.dock_monitor().is_none(),
                );
                anim_menubar = menu_anim;
                if let Some(index) = primary_monitor_index {
                    monitor_active_flags[index] |= menu_anim;
                } else if menu_anim {
                    unknown_active_monitors.push(mon_rect);
                }
                let dock_anim = dock.tick(dt, &cfg_store.data.dock, &mut actions);
                anim_dock = dock_anim;
                if let Some(index) = primary_monitor_index {
                    monitor_active_flags[index] |= dock_anim;
                } else if dock_anim {
                    unknown_active_monitors.push(dock.monitor_rect());
                }
                let island_anim = island.tick(dt, &cfg_store.data, &snap, media_widget_visible);
                anim_island = island_anim;
                if let Some(index) = primary_monitor_index {
                    monitor_active_flags[index] |= island_anim;
                } else if island_anim {
                    unknown_active_monitors.push(mon_rect);
                }
            }
            for bar in &mut secondary_menubars {
                let bar_monitor = bar.monitor_rect();
                let monitor_index = bar_monitor.and_then(|rect| {
                    monitor_refreshes.iter().position(|monitor| monitor.rect == rect)
                });
                let bar_dt = match monitor_index {
                    Some(index) => tick_dts[index],
                    None => Some(fallback_dt),
                };
                if let Some(dt) = bar_dt {
                    let anim = bar.tick(
                        dt,
                        &cfg_store.data,
                        &snap,
                        popovers.is_top_popover_open()
                            && popovers.dock_monitor() == bar_monitor,
                    );
                    anim_menubar |= anim;
                    if let Some(index) = monitor_index {
                        monitor_active_flags[index] |= anim;
                    } else if anim {
                        if let Some(rect) = bar_monitor {
                            unknown_active_monitors.push(rect);
                        }
                    }
                }
            }
            for secondary in &mut secondary_docks {
                secondary.set_active_preview(if popovers.dock_monitor() == Some(secondary.monitor_rect()) {
                    popovers.dock_preview_source_uid()
                } else {
                    None
                });
                let dock_monitor = secondary.monitor_rect();
                let monitor_index = monitor_refreshes
                    .iter()
                    .position(|monitor| monitor.rect == dock_monitor);
                let dock_dt = match monitor_index {
                    Some(index) => tick_dts[index],
                    None => Some(fallback_dt),
                };
                if let Some(dt) = dock_dt {
                    let anim = secondary.tick(dt, &secondary_config, &mut actions);
                    anim_dock |= anim;
                    if let Some(index) = monitor_index {
                        monitor_active_flags[index] |= anim;
                    } else if anim {
                        unknown_active_monitors.push(dock_monitor);
                    }
                }
            }
            let attention = island.wechat_attention();
            let motion = !cfg_store.data.island.appearance.reduced_motion;
            dock.set_wechat_attention(attention, motion && cfg_store.data.dock.bounce);
            for secondary in &mut secondary_docks {
                secondary.set_wechat_attention(attention, motion && secondary_config.bounce);
            }
        } else {
            stage_wall.tick();
        }
        for wall in &mut secondary_stage_walls {
            wall.tick();
        }
        if !cover_busy && cover_requested != Some(cover_generation) && !is_test_run && !stage_wall.open
            && !session_locked && !snap.shell_suspended() && cfg_store.data.island.enabled
            && island.visible_for_media(&cfg_store.data, &snap)
            && cfg_store.data.island.modules.media.enabled && snap.media.active
            && !snap.media.title.is_empty() && island.needs_cover()
        {
            cover_requested = Some(cover_generation);
            cover_busy = true;
            bg.send(WorkerCommand::LoadCover(cover_generation, media_track(&snap.media)));
        }
        let lyrics_decision = cfg_store.data.island.lyrics_online_decision(&snap.media.app_name);
        if lyrics_decision != LyricsOnlineDecision::Ask
            || lyrics_consent_offered.is_some_and(|generation| generation != media_track_generation)
        {
            lyrics_consent_offered = None;
        }
        if lyrics_decision == LyricsOnlineDecision::Disabled {
            island.cancel_lyrics_lookup();
        } else if !is_test_run
            && !stage_wall.open
            && !session_locked
            && !snap.shell_suspended()
            && (media_widget_visible || (cfg_store.data.island.enabled && island.shows_media()))
            && snap.media.can_lookup_lyrics()
        {
            match lyrics_decision {
                LyricsOnlineDecision::Allowed => {
                    if lyrics_lookup_in_flight.is_none() && island.begin_lyrics_lookup() {
                        lyrics_lookup_in_flight = Some(media_track_generation);
                        bg.send(WorkerCommand::LookupMediaLyrics(snap.media.clone()));
                    }
                }
                LyricsOnlineDecision::Ask => {
                    if cfg_store.data.island.enabled
                        && cfg_store.data.island.modules.media.enabled
                        && !island.has_loaded_lyrics()
                        && !island.external_subtitle_active()
                        && island.visible_for_media(&cfg_store.data, &snap)
                        && lyrics_consent_offered != Some(media_track_generation)
                    {
                        island.request_lyrics_consent();
                        lyrics_consent_offered = Some(media_track_generation);
                    }
                }
                LyricsOnlineDecision::Blocked | LyricsOnlineDecision::Disabled => {}
            }
        }
        let widget_lyric = if media_widget_visible { island.current_lyric() } else { None };
        if widget_lyric != snap.media_lyric.as_deref() {
            snap.media_lyric = widget_lyric.map(str::to_owned);
            widgets.mark_kind_dirty("media");
        }
        popovers.tick();
        widget_gallery.tick();
        let overlays_anim = overlays.tick();
        if overlays_anim {
            if let Some(index) = primary_monitor_index {
                if tick_dts[index].is_some() {
                    monitor_active_flags[index] = true;
                }
            } else {
                unknown_active_monitors.push(mon_rect);
            }
        }
        let anim_overlays = overlays.dirty;

        // Only displays that actually ticked this iteration update their cadence state.
        // Displays skipped because they were not due keep their previous animation state.
        for index in 0..monitor_refreshes.len() {
            if tick_dts[index].is_some() {
                monitor_cadences[index].finish(
                    now,
                    monitor_active_flags[index],
                    frame_targets[index],
                );
            }
        }
        let mut active_anim_monitors: Vec<ScreenRect> = Vec::new();
        let mut any_animating = false;
        for (index, cadence) in monitor_cadences.iter().enumerate() {
            if cadence.animating() {
                any_animating = true;
                if let Some(monitor) = monitor_refreshes.get(index) {
                    active_anim_monitors.push(monitor.rect);
                }
            }
        }
        for rect in unknown_active_monitors {
            any_animating = true;
            if !active_anim_monitors.contains(&rect) {
                active_anim_monitors.push(rect);
            }
        }

        // Resolve expiring overlays before relaunch and render any due offer in this frame.
        if let Some(exe) = update_flow.take_restart(!matches!(overlays.active, ActiveOverlay::None)) {
            let mut command = std::process::Command::new(&exe);
            if let Some(dir) = exe.parent() {
                command.current_dir(dir);
            }
            match command.arg("--relaunch").spawn() {
                Ok(child) => {
                    logger.info("updater", format!("已启动新版本 (pid={})", child.id()));
                    break;
                }
                Err(err) => {
                    logger.warn("updater", format!("启动新版本失败（{err}）"));
                    let effects = update_flow.restart_failed(err.to_string());
                    run_update_effects(
                        effects, &mut update_flow, &bg, &logger, &mut overlays,
                        &mut cfg_store,
                    );
                    snap.update = update_flow.status().clone();
                    settings.dirty = true;
                }
            }
        }

        let offers_blocked = session_locked || snap.shell_suspended() || stage_wall.open
            || !matches!(overlays.active, ActiveOverlay::None);
        {
            let effects = update_flow.tick(now, offers_blocked);
            if !effects.is_empty() {
                run_update_effects(
                    effects, &mut update_flow, &bg, &logger, &mut overlays,
                    &mut cfg_store,
                );
            }
        }
        prev_any_animating = any_animating;
        // 阶段计时：所有视图 tick（窗口枚举、悬停缩略图、启动动画判定都在这里）
        let t_tick_ms = iter_t0.elapsed().as_secs_f32() * 1000.0;

        // Compute effective theme & glass material (Classic Frosted Matte vs Liquid Glass)
        let dark_effective = match cfg_store.data.theme.as_str() {
            "dark" => true,
            "light" => false,
            _ => snap.dark_mode_os,
        };
        let glass_style = GlassStyle::from_config_str(&cfg_store.data.glass_style);
        let theme = Theme::for_config(
            dark_effective,
            glass_style,
            cfg_store.data.glass_blur,
            cfg_store.data.glass_opacity,
        );

        if reconcile_dock_live_previews(
            &cfg_store.data,
            &snap,
            &popovers.active,
            session_locked,
            &mut dock_live_previews,
            &mut dock_live_attempted,
            &bg,
        ) {
            popovers.dirty = true;
        }
        // Only the primary Stage Wall replaces the desktop shell.
        if stage_wall.open != prev_stage_open {
            prev_stage_open = stage_wall.open;
            if !is_test_run {
                raw_mouse::reconcile(menubar.win.hwnd(), session_locked, &snap, &stage_wall);
            }
            if stage_wall.open {
                menubar.win.hide_and_release();
                for bar in &mut secondary_menubars {
                    bar.win.hide_and_release();
                }
                dock.win.hide_and_release();
                for secondary in &mut secondary_docks {
                    secondary.win.hide_and_release();
                }
                island.win.hide_and_release();
            } else {
                first_cursor_sync = true;
                menubar.dirty = true;
                mark_docks_dirty(&mut dock, &mut secondary_docks);
                island.mark_state_dirty();
            }
        }

        // Render ONLY dirty windows, then commit DirectComposition atomically in ONE frame!
        let render_started_at = Instant::now();
        let mut rendered_any = false;
        if !stage_wall.open {
            let menu_data_changed = menubar.dirty;
            if menu_data_changed {
                menubar.render(&gpu, &cfg_store.data, &snap, &theme);
                rendered_any = true;
            }
            for bar in &mut secondary_menubars {
                if bar.dirty || menu_data_changed {
                    bar.render(&gpu, &cfg_store.data, &snap, &theme);
                    rendered_any = true;
                }
            }
        }
        if dock.settings_running != settings.open {
            dock.settings_running = settings.open;
            mark_docks_dirty(&mut dock, &mut secondary_docks);
        }
        for secondary in &mut secondary_docks {
            if secondary.settings_running != settings.open {
                secondary.settings_running = settings.open;
                secondary.dirty = true;
            }
            if secondary.dirty && !stage_wall.open {
                secondary.render(&gpu, &cfg_store.data, &secondary_config, &snap, &theme);
                rendered_any = true;
            }
        }
        if dock.dirty && !stage_wall.open {
            dock.render(&gpu, &cfg_store.data, &cfg_store.data.dock, &snap, &theme);
            rendered_any = true;
        }
        if island.dirty && !stage_wall.open {
            island.render(&gpu, &cfg_store.data, &snap, &theme);
            rendered_any = true;
        }
        if widgets.dirty {
            widgets.render(
                &gpu,
                &mut cfg_store.data,
                &snap,
                &theme,
                menubar.win.dpi_scale,
                snap.shell_suspended() || session_locked,
            );
            if widgets.take_layout_changed() {
                queue_save_cfg(&bg, &cfg_store);
            }
            rendered_any = true;
        }
        if has_preview_textures && !matches!(popovers.active, ActivePopover::DockPreview { .. }) {
            gpu.clear_window_previews();
            has_preview_textures = false;
        }
        if popovers.dirty {
            popovers.render(&gpu, &cfg_store.data, &snap, &theme);
            rendered_any = true;
        }
        if overlays.dirty {
            overlays.render(&gpu, &cfg_store.data, &snap, &theme, &mut actions);
            rendered_any = true;
        }
        let open_monitors = usize::from(stage_wall.open) + secondary_stage_walls.len();
        let stage_changed = stage_preview_monitors != open_monitors || stage_wall.dirty
            || secondary_stage_walls.iter().any(|wall| wall.dirty);
        stage_preview_monitors = open_monitors;
        let mut stage_rendered = false;
        let mut secondary_stage_rendered = Vec::new();
        // Detach hidden-in-place captures whose window is about to become a real hero card
        // BEFORE the Stage mounts it; `pending_activate_hwnd` is set by handle_events.
        reconcile_stage_hidden_live(
            &cfg_store.data,
            &mut stage_wall,
            &mut secondary_stage_walls,
            session_locked,
            &mut stage_hidden_live,
            &bg,
        );
        if stage_wall.dirty {
            stage_wall.render(&gpu, &cfg_store.data, &snap, &theme, &mut actions);
            stage_rendered = stage_wall.open;
            rendered_any |= stage_wall.open;
        }
        for (index, wall) in secondary_stage_walls.iter_mut().enumerate() {
            if wall.dirty {
                wall.render(&gpu, &cfg_store.data, &snap, &theme, &mut actions);
                if wall.open {
                    secondary_stage_rendered.push(index);
                }
                rendered_any = true;
            }
        }
        // Start/stop hidden captures for the card layout that was just rendered.
        reconcile_stage_hidden_live(
            &cfg_store.data,
            &mut stage_wall,
            &mut secondary_stage_walls,
            session_locked,
            &mut stage_hidden_live,
            &bg,
        );
        if stage_changed {
            bg.retain_stage_requests(|hwnd, pid| stage_wall.wants_preview(hwnd, pid)
                || secondary_stage_walls.iter().any(|wall| wall.wants_preview(hwnd, pid)));
        }
        if widget_gallery.dirty {
            widget_gallery.render(&gpu, &cfg_store.data, &snap, &theme);
            rendered_any = true;
        }
        if settings.dirty {
            settings.render(&gpu, &cfg_store.data, &snap, &theme, displayed_fps);
            rendered_any = true;
        }
        let dcomp_pending = take_dcomp_needs_commit();
        let presented_frame = rendered_any || dcomp_pending;
        let mut pace_non_anim_burst = false;
        let commit_started = Instant::now();
        if presented_frame {
            gpu.commit_composition();
            // Safety drain for any explicitly deferred window restores (normal Focus hero
            // switches already restore outgoing windows inside reconcile before commit).
            stage_wall.flush_deferred_releases();
            for wall in &mut secondary_stage_walls {
                wall.flush_deferred_releases();
            }
            if rendered_any && !any_animating {
                let burst = last_non_anim_commit_at.elapsed() < Duration::from_millis(6);
                last_non_anim_commit_at = Instant::now();
                pace_non_anim_burst = burst;
            }
        }
        let commit_us = commit_started.elapsed().as_micros() as u64;
        // Count real commits over wall-clock time. A wakeup with no frame, and the periodic
        // redraw of the telemetry text itself, must not inflate the displayed FPS.
        let telemetry_redraw = std::mem::take(&mut skip_next_fps_frame);
        if presented_frame && !telemetry_redraw {
            fps_window_frames = fps_window_frames.saturating_add(1);
        }
        let fps_now = Instant::now();
        let fps_elapsed = fps_now.duration_since(fps_window_started);
        if fps_elapsed >= Duration::from_secs(1) {
            let measured = fps_window_frames as f32 / fps_elapsed.as_secs_f32().max(0.001);
            let changed = (displayed_fps < 0.5) != (measured < 0.5)
                || (measured - displayed_fps).abs() >= 1.0;
            displayed_fps = measured;
            fps_window_started = fps_now;
            fps_window_frames = 0;
            if changed && settings.telemetry_visible() {
                settings.dirty = true;
                skip_next_fps_frame = true;
            }
        }
        if stage_rendered {
            stage_wall.note_render_commit(commit_us);
            log_stage_render_timing(&logger, "主屏", stage_wall.last_render_timing());
        }
        for line in stage_wall.take_diagnostics() {
            logger.info("stage-diag", format!("主屏 {line}"));
        }
        for (index, wall) in secondary_stage_walls.iter_mut().enumerate() {
            if secondary_stage_rendered.contains(&index) {
                wall.note_render_commit(commit_us);
                let rect = wall.monitor_rect();
                log_stage_render_timing(
                    &logger,
                    &format!("副屏@{},{}", rect.left, rect.top),
                    wall.last_render_timing(),
                );
            }
            for line in wall.take_diagnostics() {
                logger.info(
                    "stage-diag",
                    format!("副屏@{},{} {line}", wall.monitor_rect().left, wall.monitor_rect().top),
                );
            }
        }

        // Recover gracefully from GPU driver updates / TDR resets / RDP display transitions!
        let device_lost = menubar.win.take_device_lost()
            || secondary_menubars.iter_mut().any(|bar| bar.win.take_device_lost())
            || dock.win.take_device_lost()
            || secondary_docks.iter_mut().any(|dock| dock.win.take_device_lost())
            || island.win.take_device_lost()
            || widgets.take_device_lost()
            || popovers.win.take_device_lost()
            || overlays.win.take_device_lost()
            || stage_wall.win.take_device_lost()
            || secondary_stage_walls.iter_mut().any(|wall| wall.win.take_device_lost())
            || widget_gallery.win.take_device_lost()
            || settings.win.take_device_lost();
        if device_lost {
            logger.warn("gpu", "检测到 DXGI/D2D 设备重置 (TDR/驱动更新)，正在无损重建渲染管线");
            menubar.win.drop_gpu_resources();
            for bar in &mut secondary_menubars {
                bar.win.drop_gpu_resources();
                bar.dirty = true;
            }
            dock.win.drop_gpu_resources();
            for secondary in &mut secondary_docks {
                secondary.win.drop_gpu_resources();
                secondary.dirty = true;
            }
            island.win.drop_gpu_resources();
            widgets.drop_gpu_resources();
            popovers.win.drop_gpu_resources();
            overlays.win.drop_gpu_resources();
            stage_wall.drop_gpu_resources();
            for wall in &mut secondary_stage_walls {
                wall.drop_gpu_resources();
            }
            widget_gallery.win.drop_gpu_resources();
            settings.win.drop_gpu_resources();
            if let Ok(new_gpu) = GpuDevice::new_with_mode(renderer_mode) {
                let dpi_cur = menubar.win.dpi_scale.max(0.5);
                new_gpu.set_screen_logical_size(
                    screen_w as f32 / dpi_cur,
                    screen_h as f32 / dpi_cur,
                );
                let pin_keys: Vec<String> = cfg_store.data.pins.iter().map(|p| p.path.clone()).collect();
                new_gpu.set_pinned_icon_keys(&pin_keys);
                gpu = new_gpu;
                win11_icons_requested = false;
                if cfg_store.data.icon_style == "win11" {
                    win11_icons_requested = true;
                    bg.send(WorkerCommand::ExtractWin11Icons(win11_icon_kinds()));
                }
                bg.send(WorkerCommand::RefreshNow);
                menubar.dirty = true;
                mark_docks_dirty(&mut dock, &mut secondary_docks);
                island.mark_state_dirty();
                if cfg_store.data.widgets.enabled {
                    widgets.mark_all_dirty();
                }
                if !popovers.active.is_none() {
                    popovers.dirty = true;
                }
                if overlays.active != ActiveOverlay::None {
                    overlays.dirty = true;
                }
                mark_stage_walls_dirty(&mut stage_wall, &mut secondary_stage_walls);
                if widget_gallery.open {
                    widget_gallery.dirty = true;
                }
                if settings.open && !settings.minimized {
                    settings.dirty = true;
                }
            }
        }
        if work_area_recheck_at.is_some_and(|due| Instant::now() >= due) {
            work_area_recheck_at = None;
            let refit = std::mem::take(&mut refit_after_recheck);
            if !snap.shell_suspended() && !stage_wall.open && !session_locked {
                last_wa_check = Instant::now();
                sync_appbars(
                    &cfg_store.data,
                    menubar.win.dpi_scale,
                    &own_hwnd_set,
                    refit && should_reserve_menubar_work_area(&cfg_store.data.menubar),
                    false,
                );
            }
        }
        if !post_boot_wa_done
            && !snap.native_compatibility
            && !is_test_run
            && boot_at.elapsed() >= Duration::from_millis(220)
        {
            post_boot_wa_done = true;
            sync_appbars(
                &cfg_store.data,
                menubar.win.dpi_scale,
                &own_hwnd_set,
                true, snap.native_compatibility,
            );
        } else if post_boot_wa_done
            && !is_test_run
            && !snap.shell_suspended()
            && !stage_wall.open
            && !temp_taskbar_visible
            && last_wa_check.elapsed() >= Duration::from_secs(10)
        {
            last_wa_check = Instant::now();
            let dpi_s = menubar.win.dpi_scale;
            let top_px = if should_reserve_menubar_work_area(&cfg_store.data.menubar) {
                (32.0 * dpi_s).round() as i32
            } else {
                0
            };
            let bottom_px =
                if should_reserve_dock_work_area(&cfg_store.data.dock, false, &cfg_store.data.taskbar.mode) {
                    ((cfg_store.data.dock.icon_size + cfg_store.data.dock.bottom_offset + 22.0) * dpi_s).round() as i32
                } else {
                    0
                };
            if top_px > 0 || bottom_px > 0 {
                if set_primary_work_area_insets(top_px, bottom_px, cfg_store.data.taskbar.mode == "normal") {
                    refit_maximized_windows_to_work_area(&own_hwnd_set, &cfg_store.data.compatibility);
                }
            }
        }
        // Ordinary menus release their surfaces on close. Trim shared caches only
        // after a larger view closes and the desktop has stopped receiving input.
        let heavy_open = (settings.open && !settings.minimized)
            || stage_any_open(&stage_wall, &secondary_stage_walls)
            || widget_gallery.open
            || matches!(overlays.active,
                ActiveOverlay::Launchpad | ActiveOverlay::WidgetEditor { .. }
                    | ActiveOverlay::RelayEditor { .. });
        if was_heavy_open && !heavy_open {
            trim_pending = true;
            reclaim_pending |= low_memory;
            last_ui_activity = now;
        }
        was_heavy_open = heavy_open;

        if any_animating {
            last_ui_activity = now;
        }
        let panel_open = heavy_open || !popovers.active.is_none()
            || overlays.active != ActiveOverlay::None || island.expanded;
        let trim_due_at = gpu_trim_deadline(trim_pending, panel_open, last_ui_activity, last_trim_at);
        if trim_due_at.is_some_and(|t| now >= t) {
            trim_pending = false;
            last_trim_at = Some(now);
            // A catalog key can also be a live Dock or tray icon. Never evict shared keys.
            let mut expired = Vec::new();
            for key in catalog_textures.drain() {
                if !shared_shell_icon(&key, &cfg_store.data, &snap) {
                    gpu.forget_bitmap(&key);
                    expired.push(key);
                }
            }
            overlays.invalidate_requested_icons(&expired);
            if !expired.is_empty() {
                bg.send(WorkerCommand::InvalidateIcons(expired));
            }
            // Keep live bitmaps and swap chains. Drop only unreferenced Direct2D resources.
            unsafe { gpu.d2d_device.ClearResources(0) };
            gpu.trim_gpu_memory();
            bg.send(WorkerCommand::ReleaseIdleResources);
            if logger.is_debug() {
                let tel = query_self_telemetry();
                logger.debug(
                    "perf",
                    format!(
                        "空闲 DXGI Trim: PrivateCommit={:.1} MB | WorkingSet={:.1} MB | 纹理={}",
                        tel.private_commit_mb,
                        tel.working_set_mb,
                        gpu.cached_bitmap_count()
                    ),
                );
            }
        }
        // Passive animations postpone reclamation only until they stop. They
        // should not restart the entire user inactivity timer.
        if panel_open || had_hotkey || raw_click {
            last_memory_activity = now;
        }
        let reclaim_due_at = if reclaim_pending && !panel_open && !any_animating && !session_locked && !snap.shell_suspended() {
            let idle_at = last_memory_activity + LOW_MEMORY_IDLE_DELAY;
            Some(last_memory_reclaim_at.map_or(idle_at, |t| idle_at.max(t + LOW_MEMORY_RECLAIM_INTERVAL)))
        } else {
            None
        };
        if reclaim_due_at.is_some_and(|due| now >= due) {
            reclaim_pending = false;
            if query_self_telemetry().working_set_mb > LOW_MEMORY_WORKING_SET_MIB {
                gpu.trim_gpu_memory();
                if reclaim_idle_working_set() {
                    last_memory_reclaim_at = Some(Instant::now());
                    logger.debug("perf", "低内存模式已释放空闲工作集");
                }
            }
        }
        if backdrop_due_at.is_some_and(|due| now >= due) {
            backdrop_due_at = None;
            bg.send(WorkerCommand::RebuildBackdrop(cfg_store.data.glass_blur));
        }
        // Keep MenuBar pinned tray icons live without polling when unused (0 overhead if none pinned!)
        if !cfg_store.data.tray.pinned_apps.is_empty()
            && !is_test_run
            && !snap.shell_suspended()
            && !stage_wall.open
            && !session_locked
            && last_pinned_tray_sync.elapsed() >= Duration::from_secs(12)
        {
            last_pinned_tray_sync = now;
            bg.send(WorkerCommand::LoadTray);
        }
        // Live tray icon refresh (e.g. QQ's unread-message flashing frame). The hook
        // table changes whenever an app sends NIM_MODIFY with a new HICON; poll a
        // cheap signature only while the tray is actually being shown, and reload
        // when it changes instead of waiting for the 12s pinned sync.
        let tray_visible = !cfg_store.data.tray.pinned_apps.is_empty()
            || matches!(popovers.active, ActivePopover::Tray { .. });
        if tray_visible && !is_test_run && !snap.shell_suspended() && !stage_wall.open && !session_locked {
            let due = last_trayhook_poll.is_none_or(|t| now.duration_since(t) >= Duration::from_millis(250));
            if due {
                last_trayhook_poll = Some(now);
                let sig = macdesk_win32::trayhook::signature();
                if sig != 0 {
                    if last_trayhook_sig != 0 && sig != last_trayhook_sig {
                        bg.send(WorkerCommand::LoadTray);
                    }
                    last_trayhook_sig = sig;
                }
            }
        }
        if devices_refresh_due.is_some_and(|t| now >= t) {
            devices_refresh_due = None;
            if !is_test_run {
                bg.send(WorkerCommand::RefreshPeripherals);
            }
        }
        if devices_refresh_followup.is_some_and(|t| now >= t) {
            devices_refresh_followup = None;
            if !is_test_run {
                bg.send(WorkerCommand::RefreshPeripherals);
            }
        }

        // Exclude the synthetic 360-frame batch from single-frame diagnostics.
        let t_render_ms = iter_t0.elapsed().as_secs_f32() * 1000.0;

        // Automated 180Hz Dock Benchmark (--bench-dock)
        if bench_dock && !bench_done && boot_at.elapsed() >= Duration::from_millis(1200) {
            bench_done = true;
            let (p50, p95, p99) =
                dock.bench_hover_render(&gpu, &cfg_store.data, &snap, &theme, 360);
            let tel = query_self_telemetry();
            let line = format!(
                "BENCH_DOCK_OK renderer=\"{}\" dock_w={} dock_h={} p50_ms={:.3} p95_ms={:.3} p99_ms={:.3} private_commit_mb={:.2} working_set_mb={:.2} page_faults={} io_read_kb={:.1} io_write_kb={:.1} other_io={} textures={}",
                gpu.renderer_name,
                dock.win.width,
                dock.win.height,
                p50,
                p95,
                p99,
                tel.private_commit_mb,
                tel.working_set_mb,
                tel.page_faults,
                tel.io_read_bytes as f64 / 1024.0,
                tel.io_write_bytes as f64 / 1024.0,
                tel.other_io_ops,
                gpu.cached_bitmap_count()
            );
            logger.info("bench", &line);
            if smoke_test_secs.is_none() {
                break;
            }
        }

        // Automated Idle Soak & Smoke Test (--smoke-test <secs>)
        if let Some(secs) = smoke_test_secs {
            let warmup = secs.min(3);
            if smoke_baseline.is_none() && boot_at.elapsed() >= Duration::from_secs(warmup) {
                smoke_baseline = Some((Instant::now(), query_self_telemetry()));
            }
            if boot_at.elapsed() >= Duration::from_secs(secs) {
                let tel = query_self_telemetry();
                let (soak_s, d_read_kb, d_write_kb, d_other, d_pf) =
                    if let Some((t0, b0)) = smoke_baseline {
                        (
                            t0.elapsed().as_secs_f64(),
                            tel.io_read_bytes.saturating_sub(b0.io_read_bytes) as f64 / 1024.0,
                            tel.io_write_bytes.saturating_sub(b0.io_write_bytes) as f64 / 1024.0,
                            tel.other_io_ops.saturating_sub(b0.other_io_ops),
                            tel.page_faults.saturating_sub(b0.page_faults),
                        )
                    } else {
                        (0.0, 0.0, 0.0, 0, 0)
                    };
                logger.info("smoke", format!("{} preview_uploads={preview_uploads} upload_us={preview_upload_us} discarded={preview_discarded}", worker::smoke_counters()));
                logger.info(
                    "smoke",
                    format!(
                        "SMOKE_OK renderer=\"{}\" elapsed={:.2}s soak={:.2}s private_commit_mb={:.2} working_set_mb={:.2} delta_read_kb={:.2} delta_write_kb={:.2} delta_other_io={} delta_page_faults={} windows={} ai_text=\"{}\" proxy_active={} textures={}",
                        gpu.renderer_name,
                        boot_at.elapsed().as_secs_f32(),
                        soak_s,
                        tel.private_commit_mb,
                        tel.working_set_mb,
                        d_read_kb,
                        d_write_kb,
                        d_other,
                        d_pf,
                        snap.windows.len(),
                        snap.ai_quota.compact_text,
                        snap.proxy.active,
                        gpu.cached_bitmap_count()
                    ),
                );
                break;
            }
        }

        // 帧看门狗：统计"这一轮真正干活的时间"（不含休眠）。
        {
            let work_ms = t_render_ms;
            watchdog_frames += 1;
            if work_ms > 50.0 {
                watchdog_slow += 1;
            }
            if work_ms > watchdog_max_ms {
                watchdog_max_ms = work_ms;
            }
            if work_ms > 200.0 {
                logger.warn(
                    "perf",
                    format!(
                        "帧看门狗: 本轮耗时 {work_ms:.0}ms（消息泵 {t_pump_ms:.0} | tick {:.0} | 渲染/提交 {:.0}）animating={} menubar={anim_menubar} dock={anim_dock} island={anim_island} overlays={anim_overlays} stage={} settings={} gallery={} popover={} windows={}）",
                        t_tick_ms - t_pump_ms,
                        t_render_ms - t_tick_ms,
                        anim_menubar || anim_dock || anim_island || anim_overlays,
                        stage_wall.open,
                        settings.win.visible,
                        widget_gallery.open,
                        popovers.is_top_popover_open(),
                        snap.windows.len()
                    ),
                );
            }
            if watchdog_last_report.elapsed() >= Duration::from_secs(30) {
                logger.debug(
                    "perf",
                    format!(
                        "帧看门狗汇总: {} 轮 / 慢轮(>50ms) {} / 最长 {:.0}ms / 平均 {:.1}ms",
                        watchdog_frames,
                        watchdog_slow,
                        watchdog_max_ms,
                        watchdog_last_report.elapsed().as_secs_f32() * 1000.0
                            / watchdog_frames.max(1) as f32
                    ),
                );
                watchdog_last_report = Instant::now();
                watchdog_frames = 0;
                watchdog_slow = 0;
                watchdog_max_ms = 0.0;
            }
        }

        // Resolve the loop's pacing from each display's own limit and the displays whose
        // animations are actually running. Per-display ticking above already keeps a slower
        // display at its own cadence even when the loop runs faster for another display.
        let mut pacing = resolve_frame_pacing(
            &monitor_refreshes,
            &frame_caps,
            &active_anim_monitors,
            pace_non_anim_burst,
        );
        // Some surfaces (for example an input-driven Stage Wall repaint) are not part of
        // the tracked animation set. Bound those frames by the fastest allowed display.
        let fastest_hz = fastest_refresh_hz(&monitor_refreshes);
        let untracked_render = active_anim_monitors.is_empty() || pace_non_anim_burst;
        let fallback_fps = if untracked_render {
            max_allowed_fps(&monitor_refreshes, &frame_caps).or(fastest_hz)
        } else {
            None
        };
        if let Some(fps) = fallback_fps {
            if !matches!(pacing, FramePacing::TimeLimit(_))
                && (presented_frame || any_animating || pace_non_anim_burst)
            {
                pacing = FramePacing::TimeLimit(fps.max(1));
            }
        }
        let pacing = match pacing {
            FramePacing::TimeLimit(fps)
                if matches!(gpu.renderer_mode, RendererMode::Warp | RendererMode::LowMemory)
                    && any_animating =>
            {
                // Keep the historical WARP thrash guard (~100Hz ceiling) while a timer cap
                // is active. Display-sync mode keeps its separate 10ms guard below.
                FramePacing::TimeLimit(fps.min(100))
            }
            other => other,
        };
        if let FramePacing::TimeLimit(fps) = pacing {
            if presented_frame || any_animating || pace_non_anim_burst {
                let interval = Duration::from_secs_f64(1.0 / fps.max(1) as f64);
                let elapsed = if presented_frame {
                    render_started_at.elapsed()
                } else {
                    iter_t0.elapsed()
                };
                if elapsed < interval {
                    // This is the frame limiter itself. Queued window messages are drained on
                    // the next loop after the remaining slice; unlike DwmFlush this wait counts
                    // from the start of rendering and therefore preserves the cap.
                    std::thread::sleep(interval - elapsed);
                }
                woke_from_sleep = false;
                continue;
            }
        }

        // True 0Hz Event-Driven Idle Frame Pacing:
        // - Actively animating in display-sync mode -> wait for DWM VSync
        // - Completely idle -> sleep until the exact next clock/OSD/deadline event (up to 60s!)
        //   and wake in <50us on ANY Raw Input mouse move/click, global hotkey, or OS worker event!
        unsafe {
            // A restore after the cursor pass must not wait for another mouse event or clock tick.
            let cursor_pending = first_cursor_sync && raw_mouse::wanted(session_locked, &snap, stage_wall.open);
            if (!actions.is_empty() || cursor_pending) && !any_animating {
                woke_from_sleep = false;
            } else if in_anchor_burst && !any_animating {
                // Issue #19: after Win+D the shell raises its wallpaper host over several frames.
                // The loop is otherwise 0Hz event-driven (it would sleep until the next clock tick),
                // so the re-anchor probe would never run during the transition and the widgets would
                // visibly blink out then pop back. Stay awake at ~60Hz until the Z-order settles.
                // Only when nothing is animating: this branch pre-empts the animation pacer below,
                // and a fixed 16ms sleep would hold running animations at 60Hz instead of VSync.
                MsgWaitForMultipleObjectsEx(None, 16, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                woke_from_sleep = false;
            } else if any_animating || pace_non_anim_burst {
                // On high-refresh monitors with software WARP, pace continuous spring animations
                // smoothly to ~100Hz (10ms) so WARP CPU threads never thrash while Hardware GPU
                // runs at native display VSync!
                if matches!(gpu.renderer_mode, RendererMode::Warp | RendererMode::LowMemory) && any_animating {
                    let elapsed = last_warp_anim_at.elapsed();
                    if elapsed < Duration::from_millis(10) {
                        let rem = (Duration::from_millis(10) - elapsed).as_millis().clamp(1, 10) as u32;
                        MsgWaitForMultipleObjectsEx(None, rem, QS_ALLINPUT, MWMO_INPUTAVAILABLE);
                    }
                    last_warp_anim_at = Instant::now();
                }
                let _ = DwmFlush();
                woke_from_sleep = false;
            } else {
                let sleep_ms = if session_locked || snap.shell_suspended() {
                    30_000
                } else if !stage_wall.open && !is_raw_mouse_sink_active() {
                    16
                } else {
                    // Derive sub-second clock deadline monotonically (zero Local::now() syscall per wakeup!)
                    let approx_unix_ms =
                        clock_anchor_unix_ms + clock_anchor_instant.elapsed().as_millis() as i64;
                    let sub_ms = (approx_unix_ms.rem_euclid(1000) as u32).min(999);
                    // Wide/large clock widgets and the gallery's clock preview render `:SS`,
                    // so they need the same 1 Hz sub-second wakeup the menubar seconds clock uses.
                    let widget_seconds = (cfg_store.data.widgets.enabled
                        && widgets.clock_shows_seconds())
                        || widget_gallery.preview_shows_seconds();
                    let mut ms: u32 =
                        if (cfg_store.data.menubar.show_seconds || widget_seconds)
                            && !stage_wall.open
                        {
                            1000u32.saturating_sub(sub_ms).max(20)
                        } else {
                            let rem_sec = 59u32
                                .saturating_sub(((approx_unix_ms / 1000).rem_euclid(60)) as u32);
                            (rem_sec * 1000 + 1000u32.saturating_sub(sub_ms)).clamp(50, 60_000)
                        };
                    if !stage_wall.open {
                        if let Some(d) = menubar.next_deadline_ms() {
                            ms = ms.min(d);
                        }
                        if !cfg_store.data.tray.pinned_apps.is_empty() {
                            ms = ms.min(12_000);
                        }
                        if let Some(d) = island.next_deadline_ms() {
                            ms = ms.min(d);
                        }
                        if let Some(d) = dock.next_deadline_ms(cfg_store.data.dock.show_preview) {
                            ms = ms.min(d);
                        }
                        for secondary in &secondary_docks {
                            if let Some(d) = secondary.next_deadline_ms(secondary_config.show_preview) {
                                ms = ms.min(d);
                            }
                        }
                    }
                    // While the telemetry page is visible, drop a stale active FPS reading to
                    // idle at the end of its 1s window, then stop waking until the next frame.
                    if settings.telemetry_visible()
                        && (displayed_fps >= 0.5 || fps_window_frames > 0)
                    {
                        let rem = Duration::from_millis(1000)
                            .saturating_sub(fps_window_started.elapsed());
                        ms = ms.min(rem.as_millis().clamp(1, 1000) as u32);
                    }
                    if let Some(due) = devices_refresh_due {
                        let rem = due.saturating_duration_since(Instant::now()).as_millis() as u32;
                        ms = ms.min(rem.clamp(20, 2000));
                    }
                    if let Some(due) = devices_refresh_followup {
                        let rem = due.saturating_duration_since(Instant::now()).as_millis() as u32;
                        ms = ms.min(rem.clamp(20, 4000));
                    }
                    for bar in &secondary_menubars {
                        if let Some(d) = bar.next_deadline_ms() {
                            ms = ms.min(d);
                        }
                    }
                    if let Some(d) = popovers.next_deadline_ms() {
                        ms = ms.min(d);
                    }
                    if let Some(d) = widget_gallery.next_deadline_ms() {
                        ms = ms.min(d);
                    }
                    if let Some(d) = overlays.next_deadline_ms() {
                        ms = ms.min(d);
                    }
                    if let Some(d) = stage_wall.next_deadline_ms() {
                        ms = ms.min(d);
                    }
                    for wall in &secondary_stage_walls {
                        if let Some(d) = wall.next_deadline_ms() {
                            ms = ms.min(d);
                        }
                    }
                    if let Some((_, since, false)) = hot_corner_dwell {
                        let rem = Duration::from_millis(220).saturating_sub(since.elapsed());
                        ms = ms.min(rem.as_millis().clamp(20, 220) as u32);
                    }
                    if let Some(due) = trim_due_at.filter(|_| trim_pending) {
                        ms = ms.min(due.saturating_duration_since(Instant::now()).as_millis().clamp(20, 1000) as u32);
                    }
                    if let Some(due) = reclaim_due_at.filter(|_| reclaim_pending) {
                        ms = ms.min(due.saturating_duration_since(Instant::now()).as_millis().clamp(20, 2000) as u32);
                    }
                    if let Some(due) = backdrop_due_at {
                        ms = ms.min(due.saturating_duration_since(Instant::now()).as_millis().clamp(1, 160) as u32);
                    }
                    // Issue #19: wake in time for the desktop-layer reconcile even when otherwise
                    // idle, so a non-hook "show desktop" is picked up within ~400ms instead of a
                    // whole clock tick. Only when there is a widget on screen to reconcile — with
                    // every widget hidden this would otherwise wake the loop at 2.5Hz forever and
                    // erode the 0Hz idle design for no benefit.
                    if widgets.any_visible() {
                        let rem = Duration::from_millis(400)
                            .saturating_sub(last_widget_anchor_probe.elapsed());
                        ms = ms.min(rem.as_millis().clamp(16, 400) as u32);
                    }
                    if let Some(due) = work_area_recheck_at {
                        ms = ms.min(due.saturating_duration_since(Instant::now()).as_millis().max(1) as u32);
                    }
                    if !post_boot_wa_done && !is_test_run {
                        ms = ms.min(100);
                    }
                    if !offers_blocked && let Some(remaining) = update_flow.reminder_in(Instant::now())
                {
                    ms = ms.min(remaining.as_millis().clamp(1, 60_000) as u32);
                }
                if let Some(remaining) = update_checks.remaining(Instant::now(), auto_check, update_flow.status()) {
                    ms = ms.min(remaining.as_millis().clamp(1, 60_000) as u32);
                }
                if bench_dock && !bench_done {
                        ms = ms.min(100);
                    }
                    if let Some(secs) = smoke_test_secs {
                        let rem = Duration::from_secs(secs).saturating_sub(boot_at.elapsed());
                        ms = ms.min(rem.as_millis().clamp(50, 2000) as u32);
                    }
                    ms
                };
                MsgWaitForMultipleObjectsEx(
                    Some(&[settings_request.handle()]),
                    sleep_ms,
                    QS_ALLINPUT,
                    MWMO_INPUTAVAILABLE,
                );
                woke_from_sleep = true;
            }
        }
    }

    // 9. Graceful shutdown: unregister listeners, stop hooks/workers cleanly, restore taskbar/gamma, and reap CrashGuard!
    macdesk_win32::live_wallpaper::stop_live_wallpaper();
    close_secondary_stage_walls(&mut secondary_stage_walls, &mut own_hwnd_set, &bg);
    stage_wall.close();
    let _ = unregister_raw_mouse_sink();
    if wts_registered {
        unregister_wts_session_notifications(menubar.win.hwnd());
    }
    if !is_test_run {
        stop_keyboard_hook_thread();
        stop_osd_hook_thread();
    }
    // Drop background runtime BEFORE exit so queued SaveConfigDisk writes flush & worker threads join cleanly!
    drop(subtitle_api);
    drop(bg);
    logger.info("shutdown", "MacDesk Native exiting cleanly");
    // A spawned process can fail during startup. Always return a usable desktop first.
    if !is_test_run && !end_session_restored {
        set_taskbar_guard_hidden(false);
        set_secondary_taskbars_hidden(false);
        suppress_win10_native_osd(false);
        set_keep_awake(false);
        if cfg_store.data.night_shift.enabled {
            set_gamma_brightness(100);
            set_night_shift(false, 0);
        }
        if cfg_store.data.taskbar.mode != "normal" || temp_taskbar_visible {
            if let Some(orig) = &cfg_store.data.original {
                let explicit_disable =
                    !orig.taskbar_auto_hide && cfg_store.data.taskbar.mode == "autohide";
                set_taskbar_mode_explicit(
                    if orig.taskbar_auto_hide {
                        "autohide"
                    } else {
                        "normal"
                    },
                    explicit_disable,
                );
                restore_default_work_area(orig.taskbar_auto_hide);
            } else {
                set_taskbar_mode_explicit("normal", false);
                restore_default_work_area(get_taskbar_auto_hide());
            }
        } else {
            restore_default_work_area(get_taskbar_auto_hide());
        }
    }
    if let Some(ref mut g) = guard {
        if !end_session_restored {
            g.signal_clean_exit();
        }
    }
    drop(own_tray);
    Ok(())
}

fn configured_secondary_taskbar_hidden(cfg: &MacDeskConfig) -> bool {
    cfg.taskbar.secondary_mode.hidden(cfg.dock.secondary_enabled, cfg.taskbar.mode == "hidden")
}

fn primary_taskbar_mode(cfg: &MacDeskConfig, temporary: bool, has_secondary: bool) -> &str {
    if !temporary {
        return &cfg.taskbar.mode;
    }
    if cfg.taskbar.mode == "hidden" {
        "normal"
    } else if has_secondary && configured_secondary_taskbar_hidden(cfg) {
        &cfg.taskbar.mode
    } else {
        "hidden"
    }
}

/// Strictly evaluates whether physical cursor coordinates `(gx_phys, gy_phys)` lie inside one of
/// the 4 tight corners of the PRIMARY monitor `mon`.
/// Coordinates on any secondary monitor (left, right, above, or below `mon`) ALWAYS return `None`,
/// eliminating multi-monitor phantom Show-Desktop / Launchpad triggers (GitHub Issues #9 & #10).
fn detect_hot_corner_action<'a>(
    gx_phys: i32,
    gy_phys: i32,
    mon: ScreenRect,
    margin_px: i32,
    cfg: &'a HotCornersConfig,
) -> Option<(&'static str, &'a str)> {
    if !cfg.enabled || mon.width() <= 0 || mon.height() <= 0 {
        return None;
    }
    if gx_phys < mon.left || gx_phys >= mon.right || gy_phys < mon.top || gy_phys >= mon.bottom {
        return None;
    }
    let m = margin_px.clamp(2, 12);
    let (id, act) = if gx_phys < mon.left + m && gy_phys >= mon.bottom - m {
        ("bottom_left", cfg.bottom_left.as_str())
    } else if gx_phys >= mon.right - m && gy_phys >= mon.bottom - m {
        ("bottom_right", cfg.bottom_right.as_str())
    } else if gx_phys < mon.left + m && gy_phys < mon.top + m {
        ("top_left", cfg.top_left.as_str())
    } else if gx_phys >= mon.right - m && gy_phys < mon.top + m {
        ("top_right", cfg.top_right.as_str())
    } else {
        return None;
    };
    if act.is_empty() || act == "none" {
        None
    } else {
        Some((id, act))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secondary_stage_can_always_transfer_back_to_the_primary_monitor() -> anyhow::Result<()> {
        let mut primary = StageWallView::new(1280, 720)?;
        let primary_rect = primary.monitor_rect();
        let secondary_rect = ScreenRect {
            left: primary_rect.right,
            top: primary_rect.top,
            right: primary_rect.right + 1280,
            bottom: primary_rect.bottom,
        };
        let secondary = StageWallView::new_for_monitor(secondary_rect)?;
        let mut secondaries = vec![secondary];
        secondaries[0].set_transfer_target(Some(secondary_rect));
        assert_eq!(secondaries[0].transfer_target(), None);

        // Primary cockpit is closed: the secondary cockpit must still offer its way home.
        primary.open = false;
        secondaries[0].open = true;
        sync_stage_transfer_targets(&mut primary, &mut secondaries);
        assert_eq!(secondaries[0].transfer_target(), Some(primary_rect));
        assert_eq!(primary.transfer_target(), None);

        // With both cockpits open both directions are available.
        primary.open = true;
        sync_stage_transfer_targets(&mut primary, &mut secondaries);
        assert_eq!(secondaries[0].transfer_target(), Some(primary_rect));
        assert_eq!(primary.transfer_target(), Some(secondary_rect));

        // A closed secondary exposes no transfer target.
        secondaries[0].open = false;
        sync_stage_transfer_targets(&mut primary, &mut secondaries);
        assert_eq!(secondaries[0].transfer_target(), None);
        Ok(())
    }

    #[test]
    fn wechat_click_never_launches_or_guesses_between_windows() -> anyhow::Result<()> {
        let mut snap = AppSnapshot::default();
        let view = StageWallView::new(1280, 720)?;
        let other = StageWallView::new(1280, 720)?;
        let id = view.win.hwnd_isize();
        let pid = std::process::id();
        snap.windows.push(macdesk_core::state::WindowInfo {
            hwnd: id, pid, exe_path: "Weixin.exe".into(), ..Default::default()
        });
        assert!(matches!(wechat_alert_action(pid, &snap), AppAction::FocusWindow(h) if h == id));
        assert!(matches!(wechat_alert_action(pid+1, &snap), AppAction::ToggleNotifications(_)));
        let mut second = snap.windows[0].clone();
        second.hwnd = other.win.hwnd_isize();
        snap.windows.push(second);
        assert!(matches!(wechat_alert_action(0, &snap), AppAction::ToggleNotifications(_)));
        Ok(())
    }

    #[test]
    fn admin_start_is_optional_and_never_reprompts_or_elevates_tests() {
        let mut cfg: MacDeskConfig = serde_json::from_str("{}").unwrap();
        let args = ["--settings".to_owned(), "--other".to_owned()];
        assert!(request_admin_on_start(&cfg, &args, false, false));
        assert!(!request_admin_on_start(&cfg, &args, true, false));
        assert!(!request_admin_on_start(&cfg, &args, false, true));
        assert!(!request_admin_on_start(&cfg, &["--standard".into()], false, false));
        let child = admin_start_args(&args, Some(RendererMode::LowMemory));
        assert_eq!(child, "--admin-requested --settings --renderer=low-memory");
        assert_eq!(admin_start_args(&["--relaunch".into()], None), "--admin-requested --relaunch");
        let flags: Vec<_> = child.split_whitespace().map(str::to_string).collect();
        assert!(!request_admin_on_start(&cfg, &flags, false, false));
        cfg.start_as_admin = false;
        let loaded = serde_json::from_str(&serde_json::to_string(&cfg).unwrap()).unwrap();
        assert!(!request_admin_on_start(&loaded, &args, false, false));
    }

    #[test]
    fn copied_config_redacts_nested_secrets_without_mutating_shape() {
        let mut value = serde_json::json!({
            "aiQuota": { "apiKey": "relay-key", "label": "Codex" },
            "proxySecret": "proxy-key",
            "nested": [{ "password": "pw", "visible": true }],
        });
        redact_config_secrets(&mut value);
        assert_eq!(value["aiQuota"]["apiKey"], "<已隐藏>");
        assert_eq!(value["proxySecret"], "<已隐藏>");
        assert_eq!(value["nested"][0]["password"], "<已隐藏>");
        assert_eq!(value["nested"][0]["visible"], true);
    }

    #[test]
    fn duplicate_settings_requests_wake_only_the_matching_instance_once() -> anyhow::Result<()> {
        let name = format!("Local\\MacDeskRS_RequestTest_{}", std::process::id());
        let receiver = SettingsRequest::new(&name)?;
        let other = SettingsRequest::new(&format!("{name}_Other"))?;
        assert!(!receiver.take()?);
        let sender = SettingsRequest::new(&name)?;
        sender.send()?;
        sender.send()?;
        drop(sender);
        assert!(!other.take()?);
        let wake = unsafe {
            MsgWaitForMultipleObjectsEx(
                Some(&[receiver.handle()]),
                100,
                QS_ALLINPUT,
                MWMO_INPUTAVAILABLE,
            )
        };
        assert_eq!(wake, WAIT_OBJECT_0);
        assert!(receiver.take()?);
        assert!(!receiver.take()?);
        Ok(())
    }

    #[test]
    fn cold_launch_recovers_missing_bars_without_interrupting_login_or_updates() {
        let mut cfg = MacDeskConfig::default();
        assert!(!recover_settings_on_start(&cfg, false, false));
        cfg.dock.enabled = false;
        assert!(!recover_settings_on_start(&cfg, false, false));
        cfg.menubar.enabled = false;
        assert!(recover_settings_on_start(&cfg, false, false));
        assert!(!recover_settings_on_start(&cfg, false, true));
        assert!(!recover_settings_on_start(&cfg, true, false));
        cfg.launch_at_login = true;
        assert!(!recover_settings_on_start(&cfg, false, false));
    }

    #[test]
    fn relaunch_retries_until_the_previous_instance_releases_its_handle() {
        let name = format!("Local\\MacDeskRS_Test_{}", std::process::id());
        let old = acquire_instance(&name, Duration::ZERO).unwrap().unwrap();
        assert!(acquire_instance(&name, Duration::ZERO).unwrap().is_none());
        let next_name = name.clone();
        let next = std::thread::spawn(move || {
            acquire_instance(&next_name, Duration::from_secs(5)).unwrap().unwrap()
        });
        std::thread::sleep(Duration::from_millis(150));
        assert!(!next.is_finished());
        drop(old);
        let current = next.join().unwrap();
        assert!(acquire_instance(&name, Duration::ZERO).unwrap().is_none());
        drop(current);
        assert!(acquire_instance(&name, Duration::ZERO).unwrap().is_some());
    }

    #[test]
    fn dock_popover_window_actions_follow_their_display() {
        let monitor = ScreenRect { left: 1920, top: 0, right: 3840, bottom: 1080 };
        let mut actions = vec![
            AppAction::ClosePopovers,
            AppAction::FocusWindow(42),
            AppAction::LaunchPath("C:////test.exe".into()),
            AppAction::OpenSettings(0),
            AppAction::ToggleStageWall,
            AppAction::LaunchNewInstance("微信.lnk".into()),
        ];
        wrap_actions_on_monitor(&mut actions, monitor, 12);
        // Only window-activating actions are re-tagged; the rest stay untouched.
        assert!(matches!(actions[0], AppAction::ClosePopovers));
        assert!(matches!(
            actions[1],
            AppAction::DockOnMonitor { monitor: m, bottom_inset: 12, ref action }
                if m == monitor && matches!(**action, AppAction::FocusWindow(42))
        ));
        assert!(matches!(
            actions[2],
            AppAction::DockOnMonitor { ref action, .. } if matches!(**action, AppAction::LaunchPath(_))
        ));
        assert!(matches!(
            actions[5],
            AppAction::DockOnMonitor { monitor: m, ref action, .. }
                if m == monitor && matches!(**action, AppAction::LaunchNewInstance(_))
        ));
        assert!(matches!(actions[3], AppAction::OpenSettings(0)));
        assert!(matches!(
            actions[4],
            AppAction::DockOnMonitor { monitor: m, ref action, .. }
                if m == monitor && matches!(**action, AppAction::ToggleStageWall)
        ));
    }

    #[test]
    fn stage_wall_chain_modes_cover_presets_custom_graphs_and_independent_close() {
        let primary = ScreenRect {
            left: 0,
            top: 0,
            right: 3840,
            bottom: 2160,
        };
        let secondary = ScreenRect {
            left: 3840,
            top: 0,
            right: 6000,
            bottom: 2160,
        };
        let third = ScreenRect {
            left: -1920,
            top: 0,
            right: 0,
            bottom: 1080,
        };
        let slots = vec![
            StageDisplaySlot {
                rect: primary,
                id: "display:primary".into(),
                label: "主屏".into(),
                is_primary: true,
            },
            StageDisplaySlot {
                rect: secondary,
                id: "display:secondary".into(),
                label: "副屏 1".into(),
                is_primary: false,
            },
            StageDisplaySlot {
                rect: third,
                id: "display:third".into(),
                label: "副屏 2".into(),
                is_primary: false,
            },
        ];
        let rule = |from: &str, to: &str| StageChainRule {
            from: from.into(),
            to: to.into(),
        };

        // Independent: every launch opens only the selected screen, regardless of count.
        for monitor in [primary, secondary, third] {
            assert_eq!(
                plan_stage_toggle(monitor, &slots, &[], "independent", &[]),
                StageTogglePlan::Open {
                    trigger: monitor,
                    cascade: Vec::new(),
                }
            );
        }

        // Primary-all: main launches every connected secondary, a secondary launches only itself.
        assert_eq!(
            plan_stage_toggle(primary, &slots, &[], "primary_all", &[]),
            StageTogglePlan::Open {
                trigger: primary,
                cascade: vec![secondary, third],
            }
        );
        assert_eq!(
            plan_stage_toggle(secondary, &slots, &[], "primary_all", &[]),
            StageTogglePlan::Open {
                trigger: secondary,
                cascade: Vec::new(),
            }
        );

        // Closing always affects only the selected screen, even in a chained state.
        assert_eq!(
            plan_stage_toggle(
                primary,
                &slots,
                &[primary, secondary],
                "primary_all",
                &[],
            ),
            StageTogglePlan::Close(primary)
        );
        assert_eq!(
            plan_stage_toggle(
                secondary,
                &slots,
                &[secondary],
                "primary_all",
                &[],
            ),
            StageTogglePlan::Close(secondary)
        );

        // Custom graph supports arbitrary directed edges, transitive launches and reverse edges.
        let custom = vec![
            rule("display:primary", "display:secondary"),
            rule("display:secondary", "display:third"),
            rule("display:third", "display:primary"),
        ];
        assert_eq!(
            plan_stage_toggle(primary, &slots, &[], "custom", &custom),
            StageTogglePlan::Open {
                trigger: primary,
                cascade: vec![secondary, third],
            }
        );
        assert_eq!(
            plan_stage_toggle(secondary, &slots, &[], "custom", &custom),
            StageTogglePlan::Open {
                trigger: secondary,
                cascade: vec![primary, third],
            }
        );
        // Cycles terminate; every reachable screen is included exactly once.
        let cycle = vec![
            rule("display:primary", "display:secondary"),
            rule("display:secondary", "display:primary"),
            rule("display:secondary", "display:third"),
            rule("display:third", "display:secondary"),
        ];
        assert_eq!(
            plan_stage_toggle(secondary, &slots, &[], "custom", &cycle),
            StageTogglePlan::Open {
                trigger: secondary,
                cascade: vec![primary, third],
            }
        );
        // Rules to an unplugged display are ignored; a secondary can be configured to summon main.
        let partial = vec![
            rule("display:secondary", "display:primary"),
            rule("display:secondary", "display:gone"),
            rule("display:primary", "display:secondary"),
        ];
        assert_eq!(
            plan_stage_toggle(third, &slots, &[], "custom", &partial),
            StageTogglePlan::Open {
                trigger: third,
                cascade: Vec::new(),
            }
        );
        assert_eq!(
            plan_stage_toggle(secondary, &slots, &[], "custom", &partial),
            StageTogglePlan::Open {
                trigger: secondary,
                cascade: vec![primary],
            }
        );

        // A stale target for an unplugged monitor is a no-op, not a fallback that launches main.
        let unplugged = ScreenRect {
            left: 8000,
            top: 0,
            right: 9280,
            bottom: 1024,
        };
        assert_eq!(
            plan_stage_toggle(unplugged, &slots, &[], "primary_all", &[]),
            StageTogglePlan::Noop
        );
    }

    #[test]
    fn idle_catalog_cleanup_preserves_shell_and_live_windows() {
        let cfg = MacDeskConfig::default();
        let mut snap = AppSnapshot::default();
        assert!(shared_shell_icon("sys:finder", &cfg, &snap));
        assert!(!shared_shell_icon("test-app.exe", &cfg, &snap));
        snap.windows.push(Default::default());
        snap.windows[0].exe_path = "Test-App.exe".into();
        assert!(shared_shell_icon("test-app.exe", &cfg, &snap));
    }

    #[test]
    fn gpu_trim_waits_for_closed_panels_idle_input_and_the_previous_trim() {
        let now = Instant::now();
        assert_eq!(gpu_trim_deadline(false, false, now, None), None);
        assert_eq!(gpu_trim_deadline(true, true, now, None), None);
        assert_eq!(
            gpu_trim_deadline(true, false, now, None),
            Some(now + GPU_TRIM_IDLE_DELAY)
        );
        assert_eq!(
            gpu_trim_deadline(true, false, now + Duration::from_secs(2), Some(now)),
            Some(now + GPU_TRIM_MIN_INTERVAL)
        );
        assert_eq!(
            gpu_trim_deadline(true, false, now + Duration::from_secs(12), Some(now)),
            Some(now + Duration::from_secs(12) + GPU_TRIM_IDLE_DELAY)
        );
    }

    #[test]
    fn hot_corners_never_trigger_on_secondary_monitors() {
        let primary = ScreenRect {
            left: 0,
            top: 0,
            right: 2560,
            bottom: 1440,
        };
        let cfg = HotCornersConfig::default();

        // Secondary monitor to the RIGHT (the exact Issue #9 / #10 repro: moving along secondary bottom taskbar!)
        assert_eq!(detect_hot_corner_action(2560, 1439, primary, 4, &cfg), None);
        assert_eq!(detect_hot_corner_action(3100, 1438, primary, 4, &cfg), None);
        assert_eq!(detect_hot_corner_action(4479, 1439, primary, 4, &cfg), None);

        // Secondary monitor to the LEFT
        assert_eq!(detect_hot_corner_action(-1, 1439, primary, 4, &cfg), None);
        assert_eq!(detect_hot_corner_action(-500, 1438, primary, 4, &cfg), None);

        // Secondary monitor BELOW or ABOVE
        assert_eq!(detect_hot_corner_action(2559, 1440, primary, 4, &cfg), None);
        assert_eq!(detect_hot_corner_action(1, -1, primary, 4, &cfg), None);

        // Primary monitor true corners still trigger properly
        assert_eq!(
            detect_hot_corner_action(2558, 1438, primary, 4, &cfg),
            Some(("bottom_right", "desktop"))
        );
        assert_eq!(
            detect_hot_corner_action(2, 1438, primary, 4, &cfg),
            Some(("bottom_left", "launchpad"))
        );
    }
}
