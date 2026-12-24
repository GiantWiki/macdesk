use crate::actions::StageCapture;
use crate::updater_flow::{AssetIdentity, InstallFailure, InstallRequest, UpdateEvent};
use crossbeam_channel::{unbounded, Receiver, Sender};
use macdesk_core::dock_metrics::ScreenRect;
use macdesk_core::ai_quota::{collect_local_ai_quota, AiProviderQuota, AiQuotaCollector, AiQuotaSnapshot};
use macdesk_core::config::{
    should_reserve_menubar_work_area, AiRelayConfig, ConfigStore, DockPin, MacDeskConfig,
};
use macdesk_core::island_model::format_net_speed_short;
use macdesk_core::logger::Logger;
use macdesk_core::state::{
    AppCatalogItem, AudioState, MediaState, NotificationItem, PeripheralBattery, ProxyStatus,
    SystemStats, TrayAppItem, WallpaperItem, WeatherSnapshot,
};
use macdesk_win32::ai_relay::{discover_local_relays, query_relay_quota};
use macdesk_win32::apps::{
    discover_recommended_pins, list_recent_downloads,
};
use macdesk_win32::audio;
use macdesk_win32::brightness;
use macdesk_win32::icons::{
    decode_icon_snapshot_bgra, extract_icon_bgra, extract_tray_hicon_bgra,
    extract_win11_system_icon, extract_window_icon_bgra, IconBitmap,
};
use macdesk_win32::media::{self, MediaWatcher};
use macdesk_win32::net_stats::{
    check_privacy_in_use, query_recycle_bin_count, PrivacyRegWatcher, StatsSampler,
};
use macdesk_win32::notifications::{
    read_windows_notifications_if_changed, NotificationDirWatcher, WpnDbStamp,
};
use macdesk_win32::osd_suppress::suppress_win10_native_osd;
use macdesk_win32::peripherals::query_peripheral_snapshot;
use macdesk_win32::proxy::probe_proxy_status;
use macdesk_win32::traybridge::{
    list_tray_items, read_win11_notify_icon_snapshot,
};
use macdesk_win32::updater::{check_github_update, download_release_asset, stage_portable_update};
use macdesk_win32::util::is_os_dark_mode;
use macdesk_win32::wallpapers::{
    apply_wallpaper, build_frosted_wallpaper_bgra_with_blur, current_wallpaper, discover_wallpapers,
    extract_wallpaper_thumb_bgra, pick_file_dialog,
};
use macdesk_win32::wallhaven::fetch_featured_wallpapers;
use macdesk_win32::weather::{fetch_weather_for_city, normalize_weather_city_key};
use macdesk_win32::window_preview::{capture_window_print, session_input_idle_ms};
use macdesk_win32::windows::{
    foreground_window_geom_sig, foreground_window_hwnd, get_desktop_icons_visible,
    get_primary_monitor_rects, open_native_system_tray, scan_desktop_windows,
    set_desktop_icons_visible, spawn_desktop_window_event_hook, stop_desktop_window_event_hook,
    take_desktop_window_events, WindowScanResult,
};
use parking_lot::Mutex;
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::PCWSTR;
use windows::Win32::Foundation::{CloseHandle, HANDLE, HWND, LPARAM, WAIT_OBJECT_0, WPARAM};
use windows::Win32::System::Com::{
    CoInitializeEx, CoUninitialize, COINIT, COINIT_APARTMENTTHREADED, COINIT_MULTITHREADED,
};
use windows::Win32::System::Threading::{
    CreateEventW, GetCurrentThread, SetEvent, SetThreadPriority, WaitForMultipleObjects,
    THREAD_PRIORITY_BELOW_NORMAL,
};
use windows::Win32::UI::WindowsAndMessaging::{
    PostMessageW, EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND, EVENT_SYSTEM_MINIMIZESTART,
    EVENT_SYSTEM_MOVESIZEEND,
};

struct ComGuard(bool);

// Process-wide counters for isolated smoke runs. No per-frame tracing or disk I/O.
static SCANS: AtomicU64 = AtomicU64::new(0);
static SCAN_US: AtomicU64 = AtomicU64::new(0);
static SCAN_CHANGES: AtomicU64 = AtomicU64::new(0);
static CAPTURES: AtomicU64 = AtomicU64::new(0);
static CONVERSION_US: AtomicU64 = AtomicU64::new(0);
static QUERY_US: AtomicU64 = AtomicU64::new(0);
static QUERY_COUNT: AtomicU64 = AtomicU64::new(0);
static FALLBACK_US: AtomicU64 = AtomicU64::new(0);
static FALLBACK_COUNT: AtomicU64 = AtomicU64::new(0);
static PREVIEW_HITS: AtomicU64 = AtomicU64::new(0);
static CAPTURE_US: AtomicU64 = AtomicU64::new(0);

pub fn smoke_counters() -> String {
    format!("scans={} scan_us={} changed={} captures={} capture_us={} conversion_us={} peripheral_queries={} peripheral_us={} fallback_calls={} fallback_us={} cache_hits={}",
        SCANS.load(Ordering::Relaxed), SCAN_US.load(Ordering::Relaxed),
        SCAN_CHANGES.load(Ordering::Relaxed), CAPTURES.load(Ordering::Relaxed),
        CAPTURE_US.load(Ordering::Relaxed), CONVERSION_US.load(Ordering::Relaxed),
        QUERY_COUNT.load(Ordering::Relaxed), QUERY_US.load(Ordering::Relaxed),
        FALLBACK_COUNT.load(Ordering::Relaxed), FALLBACK_US.load(Ordering::Relaxed),
        PREVIEW_HITS.load(Ordering::Relaxed))
}

// PrintWindow can block in another application. Limit outstanding calls even
// across different HWNDs, and release the slot if thread creation fails.
#[derive(Default)]
struct PreviewJobs {
    active: HashSet<isize>,
    active_stage: HashSet<isize>,
    pending: std::collections::VecDeque<isize>,
    stage_pending: std::collections::VecDeque<(isize, Arc<StageCapture>)>,
}

struct PreviewSlot {
    jobs: Arc<Mutex<PreviewJobs>>,
    hwnd: isize,
    stage: Option<Arc<StageCapture>>,
}

struct DockLiveHandle {
    stop: Arc<AtomicBool>,
    join: Option<std::thread::JoinHandle<()>>,
}

fn dock_live_frame_interval(fps: u32) -> Duration {
    Duration::from_secs_f64(1.0 / fps.clamp(2, 30) as f64)
}

/// Steady interval for the Stage Wall's hidden live capture of minimized Chromium/Electron
/// cards that its own topmost cockpit cannot safely cover (e.g. a Chrome window on another
/// monitor while only the primary cockpit is open).
const STAGE_HIDDEN_LIVE_FPS: u32 = 10;

/// Spawn the hidden-in-place live capture thread shared by Dock hover previews and the Stage
/// Wall's cross-monitor fallback. `stage_owned` selects which config/event family drives it;
/// both use the same layered alpha-0 restore + WGC capture so the source never becomes visible.
#[allow(clippy::too_many_arguments)]
fn spawn_hidden_live(
    stage_owned: bool,
    hwnd: isize,
    pid: u32,
    ev: Sender<WorkerEvent>,
    config: Arc<Mutex<Arc<MacDeskConfig>>>,
    locked: Arc<AtomicBool>,
    fullscreen: Arc<AtomicBool>,
    stopping: Arc<AtomicBool>,
    cache: Option<Arc<Mutex<WindowPreviewCache>>>,
) -> Option<DockLiveHandle> {
    let stop = Arc::new(AtomicBool::new(false));
    let stop_thread = stop.clone();
    let join = std::thread::Builder::new()
        .name(
            if stage_owned {
                "macdesk-stage-hidden-live"
            } else {
                "macdesk-dock-live"
            }
            .into(),
        )
        .spawn(move || {
            let notify_ended = || {
                let _ = if stage_owned {
                    ev.send(WorkerEvent::StageHiddenLiveEnded { hwnd, pid })
                } else {
                    ev.send(WorkerEvent::DockLivePreviewEnded { hwnd })
                };
            };
            if !macdesk_win32::window_preview::begin_offscreen_preview(hwnd, pid) {
                // A failed begin may have left a retained lease after a partial rollback;
                // settle it so it is never stranded without a capture thread.
                let _ = macdesk_win32::window_preview::settle_offscreen_preview(hwnd);
                notify_ended();
                return;
            }
            std::thread::sleep(Duration::from_millis(260));
            let mut wgc = macdesk_win32::window_preview::WgcWindowCapture::new(hwnd);
            while !stop_thread.load(Ordering::Relaxed)
                && !stopping.load(Ordering::Relaxed)
                && !locked.load(Ordering::Relaxed)
                && !fullscreen.load(Ordering::Relaxed)
            {
                let (enabled, fps) = {
                    let cfg = config.lock();
                    if stage_owned {
                        (cfg.stage_wall.experimental_live_previews, STAGE_HIDDEN_LIVE_FPS)
                    } else {
                        (
                            cfg.dock.experimental_live_minimized,
                            cfg.dock.experimental_live_fps.clamp(2, 30),
                        )
                    }
                };
                if !enabled {
                    break;
                }
                // Keep capturing only while the lease is healthy. Anything else leaves the
                // loop and is classified explicitly below (takeover => forget style only;
                // owner stop / state drift / guard loss => restore original minimized state).
                if macdesk_win32::window_preview::offscreen_preview_health(hwnd).action()
                    != macdesk_win32::window_preview::LeaseAction::Keep
                {
                    break;
                }
                let interval = dock_live_frame_interval(fps);
                let start = Instant::now();
                let frame = wgc
                    .as_mut()
                    .and_then(|capture| capture.capture((480, 320)))
                    .or_else(|| {
                        macdesk_win32::window_preview::capture_window_print_fit(hwnd, (480, 320))
                    });
                if let Some(bmp) = frame {
                    let bmp = Arc::new(bmp);
                    if let Some(cache) = &cache {
                        cache.lock().insert(hwnd, bmp.clone());
                    }
                    let _ = if stage_owned {
                        ev.send(WorkerEvent::StageHiddenLiveFrame { hwnd, pid, bmp })
                    } else {
                        ev.send(WorkerEvent::DockLivePreviewFrame { hwnd, bmp })
                    };
                }
                let elapsed = start.elapsed();
                if elapsed < interval {
                    std::thread::sleep(interval - elapsed);
                }
            }
            // Bounded backoff retries; a persistent failure keeps the lease in both the
            // local mirror and the guard's shared table for a later retry / guard drain.
            let _ = macdesk_win32::window_preview::settle_offscreen_preview(hwnd);
            notify_ended();
        })
        .ok()?;
    Some(DockLiveHandle {
        stop,
        join: Some(join),
    })
}

impl PreviewSlot {
    #[cfg(test)]
    fn reserve(jobs: &Arc<Mutex<PreviewJobs>>, hwnd: isize) -> Option<Self> {
        Self::reserve_for(jobs, hwnd, None)
    }

    fn reserve_for(jobs: &Arc<Mutex<PreviewJobs>>, hwnd: isize, stage: Option<Arc<StageCapture>>) -> Option<Self> {
        let mut state = jobs.lock();
        let busy = state.active.contains(&hwnd) || state.active.len() >= 4;
        if let Some(request) = &stage {
            // Keep only the latest size. Never lose a resize behind a Dock job.
            state.stage_pending.retain(|(id, _)| *id != hwnd);
            if busy || state.pending.contains(&hwnd) {
                if state.stage_pending.len() >= 32 { state.stage_pending.pop_front(); }
                state.stage_pending.push_back((hwnd, request.clone()));
                return None;
            }
        } else {
            if state.pending.contains(&hwnd) || (state.active.contains(&hwnd) && !state.active_stage.contains(&hwnd)) { return None; }
            if busy {
                if state.pending.len() >= 5 { state.pending.pop_front(); }
                state.pending.push_back(hwnd);
                return None;
            }
        }
        if stage.is_some() { state.active_stage.insert(hwnd); }
        state.active.insert(hwnd);
        Some(Self { jobs: jobs.clone(), hwnd, stage })
    }

    // Hand off under the same lock so a fifth request cannot be stranded
    // between checking the queue and dropping the worker's slot.
    fn advance(&mut self) -> bool {
        let mut state = self.jobs.lock();
        state.active.remove(&self.hwnd);
        state.active_stage.remove(&self.hwnd);
        self.stage = None;
        let dock = state.pending.iter().position(|id| !state.active.contains(id));
        let next = dock.and_then(|idx| state.pending.remove(idx)).or_else(|| {
            let idx = state.stage_pending.iter().position(|(id, _)| !state.active.contains(id))?;
            let (hwnd, request) = state.stage_pending.remove(idx)?;
            state.active_stage.insert(hwnd);
            self.stage = Some(request);
            Some(hwnd)
        });
        let Some(next) = next else {
            self.hwnd = 0;
            return false;
        };
        self.hwnd = next;
        state.active.insert(next);
        true
    }
}

impl Drop for PreviewSlot {
    fn drop(&mut self) {
        if self.hwnd != 0 {
            let mut state = self.jobs.lock();
            state.active.remove(&self.hwnd);
            state.active_stage.remove(&self.hwnd);
        }
    }
}

/// Small RAM LRU of minimized-window last frames. Kept outside the app-icon cache so
/// large previews never evict Dock/Launchpad icons.
struct WindowPreviewCache {
    generation: u64,
    entries: HashMap<isize, (u32, Arc<IconBitmap>)>,
    order: std::collections::VecDeque<isize>,
}

impl WindowPreviewCache {
    const MAX_ENTRIES: usize = 16;
    fn new() -> Self {
        Self {
            generation: 0,
            entries: HashMap::with_capacity(8),
            order: std::collections::VecDeque::with_capacity(8),
        }
    }
    fn get(&mut self, hwnd: isize) -> Option<Arc<IconBitmap>> {
        let (pid, bmp) = self.entries.get(&hwnd)?;
        if *pid != macdesk_win32::windows::window_process_id(hwnd) {
            self.entries.remove(&hwnd);
            self.order.retain(|k| *k != hwnd);
            return None;
        }
        let bmp = bmp.clone();
        self.order.retain(|k| *k != hwnd);
        self.order.push_back(hwnd);
        Some(bmp)
    }
    fn insert(&mut self, hwnd: isize, bmp: Arc<IconBitmap>) {
        self.order.retain(|k| *k != hwnd);
        self.order.push_back(hwnd);
        self.entries.insert(hwnd, (macdesk_win32::windows::window_process_id(hwnd), bmp));
        while self.entries.len() > Self::MAX_ENTRIES {
            if let Some(oldest) = self.order.pop_front() {
                self.entries.remove(&oldest);
            } else {
                break;
            }
        }
    }
    /// Stores a freshly captured frame only when its contents changed. Failed captures never
    /// reach this function, so any previous good frame stays visible instead of being erased.
    fn insert_if_changed(&mut self, hwnd: isize, bmp: IconBitmap) -> bool {
        // The previous frame is already resident. Slice equality can stop at the first
        // difference and compares the last byte too, without a second lossy digest.
        if self.entries.get(&hwnd).is_some_and(|(pid, old)| {
            *pid == macdesk_win32::windows::window_process_id(hwnd) && old.width == bmp.width && old.height == bmp.height && old.pixels == bmp.pixels
        }) {
            self.order.retain(|k| *k != hwnd);
            self.order.push_back(hwnd);
            return false;
        }
        self.insert(hwnd, Arc::new(bmp));
        true
    }
    fn prune_closed(&mut self) {
        self.entries.retain(|hwnd, (pid, _)| macdesk_win32::windows::window_belongs_to_process(*hwnd, *pid));
        self.order.retain(|h| self.entries.contains_key(h));
    }
    fn clear(&mut self) {
        self.generation = self.generation.wrapping_add(1);
        self.entries.clear();
        self.order.clear();
    }
}

// Rolling frames stay in RAM. Only RequestWindowPreview should wake the UI
// and upload a bitmap for an actually minimized window.
#[cfg(test)]
fn cache_window_preview(
    cache: &Mutex<WindowPreviewCache>,
    hwnd: isize,
    bmp: IconBitmap,
) -> bool {
    cache.lock().insert_if_changed(hwnd, bmp)
}

fn update_visible_preview(cache: &Mutex<WindowPreviewCache>, hwnd: isize) -> Option<bool> {
    let generation = cache.lock().generation;
    let bmp = capture_live_preview(hwnd)?;
    let mut current = cache.lock();
    if generation != current.generation {
        return None;
    }
    Some(current.insert_if_changed(hwnd, bmp))
}

/// Captures the visible frame of `hwnd` with a non-blocking screen BitBlt. Never use
/// `PrintWindow` here: it can block forever on some Electron windows and freeze the event hub.
fn capture_live_preview(hwnd: isize) -> Option<IconBitmap> {
    let owner = macdesk_win32::windows::window_process_id(hwnd);
    let started = Instant::now();
    let mut conversion = 0;
    let result = macdesk_win32::window_preview::capture_snapshot_timed(hwnd, &mut conversion);
    CONVERSION_US.fetch_add(conversion, Ordering::Relaxed);
    CAPTURES.fetch_add(1, Ordering::Relaxed);
    CAPTURE_US.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);
    result.filter(|_| macdesk_win32::windows::window_belongs_to_process(hwnd, owner))
}

/// Queries the Recycle Bin on a detached thread. `SHQueryRecycleBinW` can block indefinitely
/// while Explorer is restarting, and it must never hold up window scanning or process exit.
/// A single in-flight query is allowed; a permanently blocked shell call is simply ignored.
fn spawn_recycle_query(
    in_flight: Arc<AtomicBool>,
    shared_recycle: Arc<AtomicU64>,
    tx: Sender<WorkerEvent>,
    notify: impl Fn() + Send + 'static,
) {
    if in_flight.swap(true, Ordering::AcqRel) {
        return;
    }
    std::thread::Builder::new()
        .name("macdesk-recycle-query".into())
        .spawn(move || {
            let count = query_recycle_bin_count();
            shared_recycle.store(count, Ordering::Relaxed);
            let _ = tx.send(WorkerEvent::RecycleCountUpdated(count));
            notify();
        })
        .ok();
}

/// Queries Bluetooth/XInput peripheral batteries on a detached thread. Device stack
/// enumeration can stall; it must never hold up window scanning or process exit.
fn spawn_peripheral_query(
    in_flight: Arc<AtomicBool>,
    tx: Sender<WorkerEvent>,
    notify: impl Fn() + Send + 'static,
) {
    if in_flight.swap(true, Ordering::AcqRel) {
        return;
    }
    // Dropped on completion, unwind, or failure to start a thread.
    struct Reset(Arc<AtomicBool>);
    impl Drop for Reset {
        fn drop(&mut self) { self.0.store(false, Ordering::Release); }
    }
    let guard = Reset(in_flight);
    let _ = std::thread::Builder::new()
        .name("macdesk-peripheral-query".into())
        .spawn(move || {
            let start = Instant::now();
            let (list, headphones) = query_peripheral_snapshot();
            QUERY_US.fetch_add(start.elapsed().as_micros() as u64, Ordering::Relaxed);
            QUERY_COUNT.fetch_add(1, Ordering::Relaxed);
            let _ = tx.send(WorkerEvent::PeripheralsUpdated(list, headphones));
            drop(guard);
            notify();
        });
}

/// Safety-net rescan period in case a shell/WinEvent notification is missed (the event hub
/// still reacts immediately to hooks; this only bounds the worst-case Dock lag).
const WINDOW_SCAN_FALLBACK_INTERVAL: Duration = Duration::from_millis(800);

fn scan_fallback(unchanged: u8, hook_running: bool) -> Duration {
    if hook_running && unchanged >= 3 {
        Duration::from_millis(1600)
    } else {
        WINDOW_SCAN_FALLBACK_INTERVAL
    }
}

/// Rolling last-visible-frame cadence for the foreground window.
const PREVIEW_ROLL_INTERVAL: Duration = Duration::from_millis(350);

const IDLE_PREVIEW_INTERVAL: Duration = Duration::from_secs(3);

fn preview_interval(unchanged: u8, idle_ms: u32) -> Duration {
    // A playing video changes every frame even when nobody is interacting.
    if idle_ms >= 5_000 {
        return IDLE_PREVIEW_INTERVAL;
    }
    // Keep moving windows responsive. Repeated identical samples back off first to ~1 s,
    // then to ~2 s for long-lived static windows. Any pixel change resets the counter and
    // returns to 350 ms, and focus/move/minimize-end events also restart the fast cadence.
    // This halves steady-state BitBlt/DIB work for static foreground windows without
    // changing capture quality or the idle (3 s) path.
    match unchanged {
        0..=2 => PREVIEW_ROLL_INTERVAL,
        3..=5 => PREVIEW_ROLL_INTERVAL * 3,
        _ => PREVIEW_ROLL_INTERVAL * 6,
    }
}

struct AppIconCacheEntry {
    bmp: Arc<IconBitmap>,
    last_used: u64,
}

/// Bounded RAM cache of already-extracted application icons, keyed by (icon key, pixel size).
/// Retain decoded copies while the panel is in use, then rely on the shared GPU cache.
struct AppIconCache {
    entries: HashMap<(String, i32), AppIconCacheEntry>,
    clock: u64,
}

impl AppIconCache {
    const MAX_ENTRIES: usize = 96;
    const EVICT_BATCH: usize = 24;

    fn new() -> Self {
        Self {
            entries: HashMap::with_capacity(128),
            clock: 0,
        }
    }

    fn get(&mut self, key: &str, px: i32) -> Option<Arc<IconBitmap>> {
        self.clock = self.clock.wrapping_add(1);
        let now = self.clock;
        let entry = self.entries.get_mut(&(key.to_string(), px))?;
        entry.last_used = now;
        Some(entry.bmp.clone())
    }

    fn insert(&mut self, key: &str, px: i32, bmp: Arc<IconBitmap>) {
        let id = (key.to_string(), px);
        if self.entries.len() >= Self::MAX_ENTRIES && !self.entries.contains_key(&id) {
            let mut victims: Vec<(u64, (String, i32))> = self
                .entries
                .iter()
                .map(|(k, e)| (e.last_used, k.clone()))
                .collect();
            victims.sort_unstable_by_key(|(ts, _)| *ts);
            for (_, k) in victims.into_iter().take(Self::EVICT_BATCH) {
                self.entries.remove(&k);
            }
        }
        self.clock = self.clock.wrapping_add(1);
        let now = self.clock;
        self.entries.insert(
            id,
            AppIconCacheEntry {
                bmp,
                last_used: now,
            },
        );
    }
}

/// Returns a shell-extracted app icon from the RAM cache, or extracts it once and caches it.
fn app_icon_cached_or_extract(
    cache: &Arc<Mutex<AppIconCache>>,
    key: &str,
    px: i32,
) -> Option<Arc<IconBitmap>> {
    if let Some(hit) = cache.lock().get(key, px) {
        return Some(hit);
    }
    let bmp = Arc::new(extract_icon_bgra(key, px)?);
    cache.lock().insert(key, px, bmp.clone());
    Some(bmp)
}

/// Ask the Windows heap manager to decommit unused heap pages. Never evict live
/// working-set pages or change the process working-set limits.
fn release_free_heap_pages() {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn HeapSetInformation(heap: *mut std::ffi::c_void, class: i32, data: *mut u32, len: usize) -> i32;
    }
    // HeapOptimizeResources, HEAP_OPTIMIZE_RESOURCES_INFORMATION { Version, Flags }.
    let mut info = [1u32, 0];
    unsafe {
        HeapSetInformation(std::ptr::null_mut(), 3, info.as_mut_ptr(), std::mem::size_of_val(&info));
    }
}

impl ComGuard {
    fn init(mode: COINIT) -> Self {
        let ok = unsafe { CoInitializeEx(None, mode).is_ok() };
        Self(ok)
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        if self.0 {
            unsafe {
                CoUninitialize();
            }
        }
    }
}

/// Resolve paths once from the active profile, including isolated test runs.
struct WorkerPaths {
    updates: PathBuf,
    dismissed: PathBuf,
}

impl WorkerPaths {
    fn new(store: &ConfigStore) -> Self {
        let dir = store.data_dir();
        Self {
            updates: dir.join("updates"),
            dismissed: dir.join("dismissed-notifs.json"),
        }
    }
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct DismissedNotifs {
    cleared_before_id: i64,
    dismissed_ids: HashSet<i64>,
}

impl DismissedNotifs {
    fn load(path: &Path) -> Self {
        std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice(&bytes).ok())
            .unwrap_or_default()
    }

    fn save(&self, path: &Path) -> std::io::Result<()> {
        macdesk_core::config::write_state_file(path, &serde_json::to_vec(self)?)
    }

    fn cap_ids(&mut self) {
        if self.dismissed_ids.len() > 2048 {
            let mut sorted: Vec<i64> = self.dismissed_ids.iter().copied().collect();
            sorted.sort_unstable();
            if let Some(&median) = sorted.get(sorted.len() / 2) {
                if median > self.cleared_before_id {
                    self.cleared_before_id = median;
                }
            }
            let cutoff = self.cleared_before_id;
            self.dismissed_ids.retain(|&id| id > cutoff);
        }
    }

    fn is_visible(&self, id: i64) -> bool {
        id > self.cleared_before_id && !self.dismissed_ids.contains(&id)
    }
}

#[derive(Debug, Clone)]
pub enum WorkerCommand {
    RefreshNow,
    LoadTray,
    OpenNativeTray,
    LoadDownloads,
    LoadCatalog,
    /// Decode Launchpad's first two pages into the small packed cache off the UI and
    /// command threads. No GPU textures are created until Launchpad requests them.
    PreloadLaunchpadIcons(Vec<String>),
    ReleaseIdleResources,
    LoadWallpapers,
    LoadAudioAndBrightness,
    LoadLogs,
    RefreshOsEnv,
    RefreshNotifications,
    ExtractIcon(String),
    ExtractIconsBatch(Vec<String>),
    ExtractWin11Icons(Vec<String>),
    InvalidateIcons(Vec<String>),
    DiscoverRecommendedPins,
    AutoDiscoverRelays,
    ToggleDesktopIcons,
    ClearDdcCache,
    ApplyWallpaper(String),
    DownloadWallpaper { id: String, url: String, target: String },
    PickLocalWallpaper,
    PickLiveWallpaper,
    PickCustomApp { launchpad: bool },
    PickMediaLyrics((String, String, String)),
    LookupMediaLyrics(MediaState),
    LoadCover(u64, (String, String, String)),
    SetVolume(u8),
    StepVolume(i32),
    ToggleMute,
    SetAudioDevice(String),
    SetAppVolume(String, u8),
    SetAppMute(String, bool),
    SetBrightness(u8),
    SeekMedia((String, String, String), f64),
    MediaCmd(&'static str),
    LaunchApp { mode: macdesk_win32::launch::LaunchMode, path: String, args: String, monitor: Option<ScreenRect> },
    EmptyRecycleBin,
    SuppressOsd(bool),
    DismissNotif(i64),
    ClearAllNotifs(i64),
    ClickTrayItem { item: TrayAppItem, right_click: bool, double_click: bool, click_pos: (i32, i32) },
    /// Forward a hover enter/leave over a MacDesk-drawn tray icon to its native app.
    HoverTrayItem { item: TrayAppItem, entered: bool },
    /// Keep a legacy tray callback in the hover state while the pointer stays on the icon.
    PulseTrayHover { item: TrayAppItem },
    /// Provide a cached last frame (or an on-demand cold capture) for a minimized window.
    RequestWindowPreview(isize),
    StartDockLivePreview { hwnd: isize, pid: u32 },
    StopDockLivePreview(isize),
    /// Hidden-in-place live capture for a Stage Wall card whose own cockpit cannot cover the
    /// minimized source window's monitor (e.g. Chrome on a secondary display while only the
    /// primary cockpit is open).
    StartStageHiddenLive { hwnd: isize, pid: u32 },
    StopStageHiddenLive(isize),
    RequestStagePreview(isize, Arc<StageCapture>),
    CheckUpdate { current_version: String },
    DownloadUpdate { asset: AssetIdentity, mirror: String },
    InstallUpdate(InstallRequest),
    SaveConfigDisk { dir: PathBuf, cfg: Box<MacDeskConfig> },
    UpdateConfig(Box<MacDeskConfig>),
    RebuildBackdrop(u8),
    FetchWeather { key: String, city: String },
    RefreshRelays,
    RefreshPeripherals,
    Shutdown,
}

/// True when a decoded tray icon snapshot carries essentially no color information
/// (e.g. QQ's grayscale "generic" snapshot). Such snapshots look wrong in the menubar,
/// so callers fall through to the executable's own colored icon instead.
fn icon_looks_monochrome(bmp: &IconBitmap) -> bool {
    let mut opaque = 0u32;
    let mut colored = 0u32;
    for px in bmp.pixels.chunks_exact(4) {
        let (b, g, r, a) = (px[0], px[1], px[2], px[3]);
        if a < 24 {
            continue;
        }
        let max = r.max(g).max(b);
        let min = r.min(g).min(b);
        opaque += 1;
        if max - min > 32 {
            colored += 1;
        }
    }
    opaque > 0 && colored * 20 < opaque
}

/// Collapse slider bursts and repeated saves. Shutdown still drains the
/// persistence commands queued before it, without starting any more UI work.
fn command_batch(commands: impl IntoIterator<Item = WorkerCommand>) -> Vec<WorkerCommand> {
    use WorkerCommand::*;
    let mut batch = Vec::with_capacity(8);
    let mut volume = None;
    let mut brightness = None;
    let mut app_volumes = HashMap::new();
    let mut saves = HashMap::new();
    let mut blur = None;
    let mut refresh = false;
    let mut shutdown = false;
    for command in commands {
        match command {
            Shutdown => {
                shutdown = true;
                break;
            }
            SetVolume(v) => volume = Some(v),
            SetBrightness(b) => brightness = Some(b),
            SetAppVolume(k, v) => { app_volumes.insert(k, v); }
            SaveConfigDisk { dir, cfg } => { saves.insert(dir, cfg); }
            RebuildBackdrop(b) => blur = Some(b),
            RefreshOsEnv => refresh = true,
            other => batch.push(other),
        }
    }
    if shutdown {
        batch.retain(|cmd| matches!(cmd, DismissNotif(_) | ClearAllNotifs(_)));
    }
    batch.extend(saves.into_iter().map(|(dir, cfg)| SaveConfigDisk { dir, cfg }));
    if shutdown {
        batch.push(Shutdown);
        return batch;
    }
    batch.extend(blur.map(RebuildBackdrop));
    if refresh {
        batch.push(RefreshOsEnv);
    }
    batch.extend(volume.map(SetVolume));
    batch.extend(brightness.map(SetBrightness));
    batch.extend(app_volumes.into_iter().map(|(k, v)| SetAppVolume(k, v)));
    batch
}

#[derive(Debug, Clone)]
pub enum WorkerEvent {
    WindowsUpdated(Box<WindowScanResult>),
    /// A native move/resize gesture finished. Stage walls use this to re-check
    /// whether a mounted window was dropped on another display or clamped back
    /// into its slot, even when the scan signature did not change.
    WindowDragEnded,
    StatsUpdated(SystemStats),
    PeripheralsUpdated(Vec<PeripheralBattery>, Vec<(String, String)>),
    OutputChanged(String, String),
    CoverReady(u64, Option<Vec<u8>>),
    AudioUpdated(Box<AudioState>),
    SeekCompleted((String, String, String), bool),
    MediaUpdated(Box<MediaState>),
    PrivacyUpdated { mic: bool, cam: bool },
    NotificationsUpdated(Vec<NotificationItem>),
    WechatFlash(u32),
    AiQuotaUpdated(Box<AiQuotaSnapshot>),
    RelaysUpdated(Vec<AiProviderQuota>),
    WeatherUpdated { key: String, weather: Box<WeatherSnapshot> },
    ProxyUpdated(Box<ProxyStatus>),
    TrayUpdated(Vec<TrayAppItem>),
    TrayActionUnavailable(String),
    AppLaunchFailed { name: String, reason: String },
    DownloadsUpdated(Vec<String>),
    RecommendedPinsReady(Vec<DockPin>),
    RelaysDiscovered(Vec<AiRelayConfig>),
    CatalogUpdated(Vec<AppCatalogItem>),
    WallpapersUpdated { list: Vec<WallpaperItem>, current: String },
    OsEnvUpdated { dark_mode: bool, desktop_icons_visible: bool, current_wallpaper: String },
    LogsUpdated { lines: Vec<String>, file_size_kb: u64, log_file_path: String },
    IconReady(String, Arc<IconBitmap>),
    RecycleCountUpdated(u64),
    StageFrame { hwnd: isize, request: Arc<StageCapture>, bmp: Arc<IconBitmap> },
    WindowPreviewReady { hwnd: isize, bmp: Arc<IconBitmap> },
    DockLivePreviewFrame { hwnd: isize, bmp: Arc<IconBitmap> },
    DockLivePreviewEnded { hwnd: isize },
    StageHiddenLiveFrame { hwnd: isize, pid: u32, bmp: Arc<IconBitmap> },
    StageHiddenLiveEnded { hwnd: isize, pid: u32 },
    WindowPreviewsCleared,
    BackdropReady { blur: u8, bmp: Arc<IconBitmap> },
    PruneTrayIcons(HashSet<String>),
    VolumeOsd { volume: u8, muted: bool },
    BrightnessOsd { brightness: u8 },
    WallpaperApplied(String),
    LiveWallpaperPicked(String),
    LiveWallpaperFailed(String),
    WallpaperDownloadFailed { id: String, reason: String },
    PickedAppToPin(String),
    PickedLaunchpadApp(String),
    MediaLyricsLoaded {
        track: (String, String, String),
        result: Result<macdesk_core::lyrics::Lyrics, String>,
    },
    MediaLyricsMatched(Option<macdesk_core::lyrics::Lyrics>),
    Update(UpdateEvent),
}

fn install_update(request: InstallRequest) -> Result<PathBuf, InstallFailure> {
    let package = &request.package;
    macdesk_win32::updater::install_dir()
        .and_then(|dir| stage_portable_update(package, &dir, request.expected))
        .map_err(|err| InstallFailure {
            error: format!("{err:#}"),
            keep_package: package.is_file(),
        })
}

pub struct BackgroundRuntime {
    pub cmd_tx: Sender<WorkerCommand>,
    pub event_rx: Receiver<WorkerEvent>,
    stop: Arc<AtomicBool>,
    stop_event_raw: isize,
    hub_wake_raw: isize,
    wake_pending: Arc<AtomicBool>,
    session_locked: Arc<AtomicBool>,
    fullscreen_active: Arc<AtomicBool>,
    window_previews: Arc<Mutex<WindowPreviewCache>>,
    preview_jobs: Arc<Mutex<PreviewJobs>>,
    own_hwnds: Arc<Mutex<HashSet<isize>>>,
    shared_dpi: Arc<Mutex<f32>>,
    threads: Vec<std::thread::JoinHandle<()>>,
}

impl BackgroundRuntime {
    pub fn start(
        wake_hwnd: isize,
        wake_msg: u32,
        dpi_scale: f32,
        store: &ConfigStore,
        logger: Arc<Logger>,
    ) -> Self {
        let (cmd_tx, cmd_rx) = unbounded::<WorkerCommand>();
        let (event_tx, event_rx) = unbounded::<WorkerEvent>();
        let stop = Arc::new(AtomicBool::new(false));
        let wake_pending = Arc::new(AtomicBool::new(false));
        let session_locked = Arc::new(AtomicBool::new(false));
        let fullscreen_active = Arc::new(AtomicBool::new(false));
        // NEVER run blocking DDC/CI I2C (~61ms NVIDIA DPC hitch!) or SHQueryRecycleBinW (~17ms disk I/O)
        // synchronously on the main thread during boot! Brightness is queried lazily when Control Center opens,
        // and recycle bin count is deferred gently in the background hub.
        let shared_brightness = Arc::new(AtomicI32::new(-1));
        let shared_recycle = Arc::new(AtomicU64::new(0));
        let recycle_in_flight = Arc::new(AtomicBool::new(false));
        let peripherals_in_flight = Arc::new(AtomicBool::new(false));
        let bri_written_at: Arc<Mutex<Option<Instant>>> = Arc::new(Mutex::new(None));
        let own_hwnds = Arc::new(Mutex::new(HashSet::new()));
        let paths = WorkerPaths::new(store);
        let dismissed_notifs = Arc::new(Mutex::new(DismissedNotifs::load(&paths.dismissed)));
        let seen_icons: Arc<Mutex<HashSet<String>>> = Arc::new(Mutex::new(HashSet::with_capacity(64)));
        let app_icons: Arc<Mutex<AppIconCache>> = Arc::new(Mutex::new(AppIconCache::new()));
        let cfg_shared = Arc::new(Mutex::new(Arc::new(store.data.clone())));
        let preview_jobs = Arc::new(Mutex::new(PreviewJobs::default()));
        let window_previews: Arc<Mutex<WindowPreviewCache>> =
            Arc::new(Mutex::new(WindowPreviewCache::new()));
        let shared_dpi = Arc::new(Mutex::new(dpi_scale.max(0.5)));
        let backdrop_sig: Arc<Mutex<Option<(String, u64, u64, i32, i32, u8)>>> = Arc::new(Mutex::new(None));

        // Create kernel event handles for zero-polling OS-event waits
        let stop_event = unsafe {
            CreateEventW(None, true, false, PCWSTR::null()).unwrap_or(HANDLE::default())
        };
        let win_wake_event = unsafe {
            CreateEventW(None, false, true, PCWSTR::null()).unwrap_or(HANDLE::default())
        };
        let media_wake_event = unsafe {
            CreateEventW(None, false, false, PCWSTR::null()).unwrap_or(HANDLE::default())
        };
        let hub_wake_event = unsafe {
            CreateEventW(None, false, false, PCWSTR::null()).unwrap_or(HANDLE::default())
        };

        let stop_event_raw = stop_event.0 as isize;
        let hub_wake_raw = hub_wake_event.0 as isize;
        let win_wake_raw = win_wake_event.0 as isize;
        let media_wake_raw = media_wake_event.0 as isize;

        let make_notify = || {
            let wp = wake_pending.clone();
            move || unsafe {
                if wake_hwnd != 0 && !wp.swap(true, Ordering::AcqRel) {
                    let _ = PostMessageW(
                        Some(HWND(wake_hwnd as *mut _)),
                        wake_msg,
                        WPARAM(0),
                        LPARAM(0),
                    );
                }
            }
        };

        let mut threads: Vec<std::thread::JoinHandle<()>> = Vec::with_capacity(4);


        // Thread 0: Zero-wakeup CoreAudio IAudioEndpointVolumeCallback + IMMNotificationClient
        // (NO sleep(250ms), NO extra bridge thread — direct event push!)
        {
            let ev_tx_v = event_tx.clone();
            let ev_tx_d = event_tx.clone();
            let notify_v = make_notify();
            let notify_d = make_notify();
            let notify_p = make_notify();
            let tx_p = event_tx.clone();
            let refreshing = peripherals_in_flight.clone();
            if let Some(h) = audio::spawn_volume_callback_thread(
                move |vol, muted| {
                    let _ = ev_tx_v.send(WorkerEvent::VolumeOsd { volume: vol, muted });
                    notify_v();
                },
                move || {
                    let st = audio::query_audio_state();
                    let _ = ev_tx_d.send(WorkerEvent::OutputChanged(st.default_id.clone(), st.device_name.clone()));
                    let _ = ev_tx_d.send(WorkerEvent::AudioUpdated(Box::new(st)));
                    notify_d();
                },
                move || spawn_peripheral_query(refreshing.clone(), tx_p.clone(), notify_p.clone()),
                stop_event,
            ) {
                threads.push(h);
            }
        }

        // Thread 1: Pure blocking command executor & on-demand lazy data loader (0 wakeups/sec at idle!)
        {
            let shared_bri_c = shared_brightness.clone();
            let shared_rec_c = shared_recycle.clone();
            let recycle_in_flight_c = recycle_in_flight.clone();
            let peripherals_in_flight_c = peripherals_in_flight.clone();
            let bri_written_c = bri_written_at.clone();
            let ev_tx = event_tx.clone();
            let dismissed_c = dismissed_notifs.clone();
            let seen_c = seen_icons.clone();
            let app_icons_c = app_icons.clone();
            let cfg_c = cfg_shared.clone();
            let locked_c = session_locked.clone();
            let fs_c = fullscreen_active.clone();
            let preview_cache_c = window_previews.clone();
            let dpi_c = shared_dpi.clone();
            let bsig_c = backdrop_sig.clone();
            let log_c = logger.clone();
            let notify = make_notify();
            let notify_bg = make_notify();
            let notify_preview = make_notify();
            let preview_capture_inflight = preview_jobs.clone();
            let preview_stop = stop.clone();

            if let Ok(h) = std::thread::Builder::new()
                .name("macdesk-cmd-worker".into())
                .spawn(move || {
                    let _com = ComGuard::init(COINIT_APARTMENTTHREADED);
                    unsafe {
                        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                    }
                    let mut installer: Option<std::thread::JoinHandle<()>> = None;
                    let mut catalog_loaded = false;
                    let packed_icons =
                        Arc::new(Mutex::new(crate::shell_batch::PackedIcons::default()));
                    let mut cached_catalog: Vec<AppCatalogItem> = Vec::new();
                    let mut wallpapers_loaded = false;
                    let mut cached_wallpapers: Vec<WallpaperItem> = Vec::new();
                    let cached_remote_wallpapers = Arc::new(Mutex::new(Vec::<WallpaperItem>::new()));
                    let mut dock_live: HashMap<isize, DockLiveHandle> = HashMap::new();
                    let mut stage_hidden_live: HashMap<isize, DockLiveHandle> = HashMap::new();

                    // Pure blocking recv() — literally 0.000% idle CPU and 0 wakeups/sec!
                    while let Ok(first_cmd) = cmd_rx.recv() {
                        let commands = std::iter::once(first_cmd).chain(cmd_rx.try_iter());
                        for cmd in command_batch(commands) {
                            match cmd {
                                WorkerCommand::Shutdown => {
                                    for (_, mut handle) in dock_live.drain() {
                                        handle.stop.store(true, Ordering::Relaxed);
                                        if let Some(join) = handle.join.take() {
                                            let _ = join.join();
                                        }
                                    }
                                    for (_, mut handle) in stage_hidden_live.drain() {
                                        handle.stop.store(true, Ordering::Relaxed);
                                        if let Some(join) = handle.join.take() {
                                            let _ = join.join();
                                        }
                                    }
                                    // Defense in depth: retry any lease whose worker-exit
                                    // restore failed transiently before the process exits.
                                    macdesk_win32::window_preview::restore_all_offscreen_previews();
                                    // A file swap must finish or roll back before this process exits.
                                    if let Some(task) = installer.take() {
                                        let _ = task.join();
                                    }
                                    return;
                                }
                                WorkerCommand::LoadTray => {
                                    let items = list_tray_items();
                                    let mut active_keys: HashSet<String> =
                                        HashSet::with_capacity(items.len());
                                    let mut new_icons = Vec::new();
                                    {
                                        let mut seen = seen_c.lock();
                                        for t in &items {
                                            if !t.icon_key.is_empty() {
                                                active_keys.insert(t.icon_key.clone());
                                                if seen.insert(t.icon_key.clone()) {
                                                    new_icons.push((
                                                        t.icon_key.clone(),
                                                        t.h_icon,
                                                        t.hwnd,
                                                        t.exe_path.clone(),
                                                    ));
                                                }
                                            }
                                        }
                                        let before = seen.len();
                                        seen.retain(|k| {
                                            (!k.starts_with("tray:")
                                                && !k.starts_with("win11-snap:")
                                                && !k.starts_with("tray-hook:"))
                                                || active_keys.contains(k)
                                        });
                                        if seen.len() < before {
                                            let _ = ev_tx
                                                .send(WorkerEvent::PruneTrayIcons(active_keys));
                                        }
                                    }
                                    for (key, h_icon, hwnd, exe_path) in new_icons {
                                        let snap_bmp = key
                                            .strip_prefix("win11-snap:")
                                            .and_then(read_win11_notify_icon_snapshot)
                                            .and_then(|bytes| decode_icon_snapshot_bgra(&bytes, 64))
                                            .filter(|bmp| !icon_looks_monochrome(bmp));
                                        // Hook-owned icons are live per-frame handles; never
                                        // fall back to the exe/window icon for them, or a
                                        // transient extract failure (or a monochrome frame) would
                                        // permanently cache a stale default icon.
                                        let is_hook_key = key.starts_with("tray-hook:");
                                        let bmp_opt = extract_tray_hicon_bgra(h_icon, 48)
                                            .or(snap_bmp)
                                            .or_else(|| {
                                                if is_hook_key {
                                                    None
                                                } else if !exe_path.is_empty() {
                                                    extract_icon_bgra(&exe_path, 64)
                                                } else {
                                                    None
                                                }
                                            })
                                            .or_else(|| {
                                                if is_hook_key {
                                                    None
                                                } else {
                                                    extract_window_icon_bgra(hwnd, 64)
                                                }
                                            });
                                        if let Some(bmp) = bmp_opt {
                                            let _ = ev_tx
                                                .send(WorkerEvent::IconReady(key, Arc::new(bmp)));
                                        } else {
                                            // Allow retry on next tray open if transient failure occurred
                                            seen_c.lock().remove(&key);
                                        }
                                    }
                                    let _ = ev_tx.send(WorkerEvent::TrayUpdated(items));
                                    notify();
                                }
                                WorkerCommand::LoadDownloads => {
                                    let dl = list_recent_downloads(24);
                                    let _ = ev_tx.send(WorkerEvent::DownloadsUpdated(dl));
                                    notify();
                                }
                                WorkerCommand::ReleaseIdleResources => {
                                    // GPU textures remain available on reopen. No shell calls on the UI thread.
                                    app_icons_c.lock().entries.clear();
                                    release_free_heap_pages();
                                }
                                WorkerCommand::LoadCatalog => {
                                    let fresh_scan = !catalog_loaded;
                                    if fresh_scan {
                                        cached_catalog = crate::shell_batch::catalog();
                                        catalog_loaded = true;
                                    }
                                    let _ = ev_tx
                                        .send(WorkerEvent::CatalogUpdated(cached_catalog.clone()));
                                    notify();
                                }
                                WorkerCommand::LoadWallpapers => {
                                    log_c.debug("wallpaper", "开始加载本地与在线壁纸目录");
                                    if !wallpapers_loaded {
                                        cached_wallpapers = discover_wallpapers();
                                        wallpapers_loaded = true;

                                        // Keep the gallery responsive and the command worker free
                                        // while Wallhaven is unavailable or slow. Local wallpapers
                                        // are delivered immediately, followed by the optional feed.
                                        let local = cached_wallpapers.clone();
                                        let remote_cache = cached_remote_wallpapers.clone();
                                        let ev_tx_online = ev_tx.clone();
                                        let notify_online = notify_bg.clone();
                                        let seen_online = seen_c.clone();
                                        let log_online = log_c.clone();
                                        let _ = std::thread::Builder::new()
                                            .name("macdesk-wallhaven-catalog".into())
                                            .spawn(move || {
                                                let online = match fetch_featured_wallpapers() {
                                                    Ok(items) => items,
                                                    Err(err) => {
                                                        log_online.warn(
                                                            "wallpaper",
                                                            format!("在线壁纸目录暂时不可用: {err}"),
                                                        );
                                                        return;
                                                    }
                                                };
                                                // Publish the catalog before downloading any media. A slow
                                                // thumbnail host must not hide the remote cards or block the
                                                // local gallery. Each thumbnail below invalidates the exact
                                                // card as soon as its cache entry becomes available.
                                                let mut list = local;
                                                let mut remote = Vec::new();
                                                for wall in &online {
                                                    if let Some(existing) = list.iter_mut().find(|existing| {
                                                        existing.path.eq_ignore_ascii_case(&wall.path)
                                                    }) {
                                                        *existing = wall.clone();
                                                    } else {
                                                        list.push(wall.clone());
                                                    }
                                                    remote.push(wall.clone());
                                                }
                                                *remote_cache.lock() = remote;
                                                let _ = ev_tx_online.send(WorkerEvent::WallpapersUpdated {
                                                    list,
                                                    current: current_wallpaper(),
                                                });
                                                notify_online();

                                                for wall in &online {
                                                    let thumb_dir = Path::new(&wall.path)
                                                        .parent()
                                                        .unwrap_or_else(|| Path::new("."))
                                                        .join(".cache");
                                                    let thumb_path = thumb_dir
                                                        .join(format!("{}.jpg", wall.id));
                                                    if !thumb_path.exists()
                                                        && macdesk_win32::wallhaven::is_allowed_thumbnail_url(
                                                            &wall.thumbnail_url,
                                                        )
                                                    {
                                                        let _ = macdesk_win32::winhttp::http_download_to_file(
                                                            &wall.thumbnail_url,
                                                            &thumb_path,
                                                            concat!("User-Agent: MacDesk/", env!("CARGO_PKG_VERSION"), "\r\n"),
                                                            8_000,
                                                        );
                                                    }
                                                    if let Some(bmp) = extract_wallpaper_thumb_bgra(
                                                        &thumb_path.to_string_lossy(),
                                                        260,
                                                        146,
                                                    ) {
                                                        seen_online.lock().insert(wall.thumb_key.clone());
                                                        let _ = ev_tx_online.send(WorkerEvent::IconReady(
                                                            wall.thumb_key.clone(),
                                                            Arc::new(bmp),
                                                        ));
                                                        notify_online();
                                                    }
                                                }
                                            });
                                    }
                                    let cur = current_wallpaper();
                                    let mut visible = cached_wallpapers.clone();
                                    for wall in cached_remote_wallpapers.lock().iter().cloned() {
                                        if let Some(existing) = visible.iter_mut().find(|existing| {
                                            existing.path.eq_ignore_ascii_case(&wall.path)
                                        }) {
                                            *existing = wall;
                                        } else {
                                            visible.push(wall);
                                        }
                                    }
                                    let _ = ev_tx.send(WorkerEvent::WallpapersUpdated {
                                        list: visible.clone(),
                                        current: cur,
                                    });
                                    notify();
                                    let mut to_thumb = Vec::new();
                                    {
                                        let mut seen = seen_c.lock();
                                        for w in &visible {
                                            if seen.insert(w.thumb_key.clone()) {
                                                let thumb_path = if w.remote && !Path::new(&w.path).exists() {
                                                    let thumb = Path::new(&w.path)
                                                        .parent()
                                                        .unwrap_or_else(|| Path::new("."))
                                                        .join(".cache")
                                                        .join(format!("{}.jpg", w.id));
                                                    if !thumb.exists()
                                                        && macdesk_win32::wallhaven::is_allowed_thumbnail_url(
                                                            &w.thumbnail_url,
                                                        )
                                                    {
                                                        let _ = macdesk_win32::winhttp::http_download_to_file(
                                                            &w.thumbnail_url,
                                                            &thumb,
                                                            concat!("User-Agent: MacDesk/", env!("CARGO_PKG_VERSION"), "\r\n"),
                                                            15_000,
                                                        );
                                                    }
                                                    thumb.to_string_lossy().to_string()
                                                } else {
                                                    w.path.clone()
                                                };
                                                to_thumb.push((w.thumb_key.clone(), thumb_path));
                                            }
                                        }
                                    }
                                    let mut sent = false;
                                    for (key, path) in to_thumb {
                                        if let Some(bmp) =
                                            extract_wallpaper_thumb_bgra(&path, 260, 146)
                                        {
                                            let _ = ev_tx
                                                .send(WorkerEvent::IconReady(key, Arc::new(bmp)));
                                            sent = true;
                                        }
                                    }
                                    if sent {
                                        notify();
                                    }
                                }
                                WorkerCommand::LoadAudioAndBrightness => {
                                    let st = audio::query_audio_state();
                                    let _ = ev_tx.send(WorkerEvent::AudioUpdated(Box::new(st)));
                                    let recent_write = bri_written_c
                                        .lock()
                                        .is_some_and(|t| t.elapsed() < Duration::from_secs(3));
                                    if !recent_write {
                                        let hw_bri = brightness::query_ddc_brightness();
                                        if hw_bri >= 0 {
                                            shared_bri_c.store(hw_bri, Ordering::Relaxed);
                                        }
                                    }
                                    unsafe {
                                        let _ = SetEvent(HANDLE(hub_wake_raw as *mut _));
                                    }
                                    notify();
                                }
                                WorkerCommand::LoadLogs => {
                                    let lines = log_c.read_tail_lines(120);
                                    let size_kb = log_c.file_size_kb();
                                    let path = log_c.log_file().to_string_lossy().to_string();
                                    let _ = ev_tx.send(WorkerEvent::LogsUpdated {
                                        lines,
                                        file_size_kb: size_kb,
                                        log_file_path: path,
                                    });
                                    notify();
                                }
                                WorkerCommand::RefreshOsEnv => {
                                    let wall = current_wallpaper();
                                    let _ = ev_tx.send(WorkerEvent::OsEnvUpdated {
                                        dark_mode: is_os_dark_mode(),
                                        desktop_icons_visible: get_desktop_icons_visible(),
                                        current_wallpaper: wall.clone(),
                                    });
                                    // ONLY re-decode & Gaussian-blur the 4K wallpaper when the wallpaper
                                    // file or monitor resolution actually changed (skips wasted WIC + GPU
                                    // texture churn on Dark/Light mode WM_SETTINGCHANGE broadcasts!).
                                    let (mon, _) = get_primary_monitor_rects();
                                    let mw = mon.width().max(1280);
                                    let mh = mon.height().max(720);
                                    let blur_pct = cfg_c.lock().glass_blur;
                                    let sig = wallpaper_backdrop_sig(&wall, mw, mh, blur_pct);
                                    let changed = bsig_c.lock().as_ref() != Some(&sig);
                                    if changed {
                                        if let Some(bmp) = build_frosted_wallpaper_bgra_with_blur(&wall, mw, mh, blur_pct) {
                                            *bsig_c.lock() = Some(sig);
                                            let _ = ev_tx.send(WorkerEvent::BackdropReady { blur: blur_pct, bmp: Arc::new(bmp) });
                                        }
                                    }
                                    notify();
                                }
                                WorkerCommand::RefreshNotifications => {
                                    let mut stamp = None;
                                    if let Some(raw) =
                                        read_windows_notifications_if_changed(25, &mut stamp)
                                    {
                                        let d = dismissed_c.lock();
                                        let vis: Vec<_> = raw
                                            .into_iter()
                                            .filter(|n| d.is_visible(n.id))
                                            .collect();
                                        let _ = ev_tx.send(WorkerEvent::NotificationsUpdated(vis));
                                        notify();
                                    }
                                }
                                WorkerCommand::RefreshNow => {
                                    catalog_loaded = false;
                                    *packed_icons.lock() = crate::shell_batch::PackedIcons::default();
                                    wallpapers_loaded = false;
                                    let st = audio::query_audio_state();
                                    let _ = ev_tx.send(WorkerEvent::AudioUpdated(Box::new(st)));
                                    spawn_recycle_query(
                                        recycle_in_flight_c.clone(),
                                        shared_rec_c.clone(),
                                        ev_tx.clone(),
                                        notify.clone(),
                                    );
                                    let wall = current_wallpaper();
                                    let _ = ev_tx.send(WorkerEvent::OsEnvUpdated {
                                        dark_mode: is_os_dark_mode(),
                                        desktop_icons_visible: get_desktop_icons_visible(),
                                        current_wallpaper: wall.clone(),
                                    });
                                    let (mon, _) = get_primary_monitor_rects();
                                    let mw = mon.width().max(1280);
                                    let mh = mon.height().max(720);
                                    let blur_pct = cfg_c.lock().glass_blur;
                                    let sig = wallpaper_backdrop_sig(&wall, mw, mh, blur_pct);
                                    if let Some(bmp) = build_frosted_wallpaper_bgra_with_blur(&wall, mw, mh, blur_pct) {
                                        *bsig_c.lock() = Some(sig);
                                        let _ = ev_tx.send(WorkerEvent::BackdropReady { blur: blur_pct, bmp: Arc::new(bmp) });
                                    }
                                    let ai_cfg = cfg_c.lock().ai_quota.clone();
                                    if ai_cfg.enabled {
                                        let ai = collect_local_ai_quota(&ai_cfg);
                                        let _ = ev_tx.send(WorkerEvent::AiQuotaUpdated(Box::new(ai)));
                                        let enabled_relays: Vec<_> = ai_cfg
                                            .relays
                                            .iter()
                                            .filter(|r| r.enabled)
                                            .cloned()
                                            .collect();
                                        if !enabled_relays.is_empty() {
                                            let ev_r = ev_tx.clone();
                                            let notify_r = notify_bg.clone();
                                            let show_used = ai_cfg.show_used_pct;
                                            let low_thr = ai_cfg.low_threshold;
                                            std::thread::spawn(move || {
                                                let results: Vec<AiProviderQuota> = enabled_relays
                                                    .iter()
                                                    .map(|r| query_relay_quota(r, show_used, low_thr))
                                                    .collect();
                                                let _ = ev_r.send(WorkerEvent::RelaysUpdated(results));
                                                notify_r();
                                            });
                                        }
                                    }
                                    unsafe {
                                        let _ = SetEvent(HANDLE(win_wake_raw as *mut _));
                                        let _ = SetEvent(HANDLE(hub_wake_raw as *mut _));
                                    }
                                    notify();
                                }
                                WorkerCommand::ExtractIcon(path) => {
                                    if let Some(bmp) =
                                        app_icon_cached_or_extract(&app_icons_c, &path, 96)
                                    {
                                        let _ = ev_tx
                                            .send(WorkerEvent::IconReady(path, bmp));
                                        notify();
                                    }
                                }
                                WorkerCommand::ExtractIconsBatch(paths) => {
                                    let icon_px = if *dpi_c.lock() >= 1.75 { 144 } else { 112 };
                                    let mut sent = 0usize;
                                    let mut emit = |path, bmp| {
                                        let _ = ev_tx.send(WorkerEvent::IconReady(path, bmp));
                                        sent += 1;
                                        if sent % 6 == 0 {
                                            notify();
                                        }
                                    };
                                    let mut missing = Vec::new();
                                    for path in paths {
                                        if let Some(bmp) = app_icons_c.lock().get(&path, icon_px) {
                                            emit(path, bmp);
                                        } else if let Some(image) =
                                            packed_icons.lock().get(&path, icon_px)
                                        {
                                            emit(path, Arc::new(image));
                                        } else {
                                            missing.push(path);
                                        }
                                    }
                                    let images = crate::shell_batch::icons(&missing, icon_px);
                                    for (path, image) in missing.into_iter().zip(images) {
                                        if let Some(image) = image {
                                            packed_icons
                                                .lock()
                                                .insert(&path, icon_px, &image);
                                            // Send each result immediately, including batches larger than the LRU.
                                            emit(path, Arc::new(image));
                                        }
                                    }
                                    if sent % 6 != 0 {
                                        notify();
                                    }
                                }
                                WorkerCommand::PreloadLaunchpadIcons(paths) => {
                                    let icon_px = if *dpi_c.lock() >= 1.75 { 144 } else { 112 };
                                    let packed = packed_icons.clone();
                                    let app_icons = app_icons_c.clone();
                                    let log_warm = log_c.clone();
                                    let _ = std::thread::Builder::new()
                                        .name("macdesk-launchpad-warm".into())
                                        .spawn(move || {
                                            let mut missing = Vec::new();
                                            for path in paths {
                                                if app_icons.lock().get(&path, icon_px).is_some()
                                                    || packed.lock().get(&path, icon_px).is_some()
                                                {
                                                    continue;
                                                }
                                                missing.push(path);
                                            }
                                            if missing.is_empty() {
                                                return;
                                            }
                                            // Split a full-catalog warmup across at most three
                                            // short-lived decoders so all pages settle in a few
                                            // seconds instead of one long sequential batch.
                                            let workers = missing.len().div_ceil(64).clamp(1, 3);
                                            let chunk_size = missing.len().div_ceil(workers);
                                            let images: Vec<_> = std::thread::scope(|scope| {
                                                let handles: Vec<_> = missing
                                                    .chunks(chunk_size)
                                                    .map(|chunk| {
                                                        scope.spawn(move || {
                                                            crate::shell_batch::icons(
                                                                chunk, icon_px,
                                                            )
                                                        })
                                                    })
                                                    .collect();
                                                handles
                                                    .into_iter()
                                                    .flat_map(|handle| {
                                                        handle.join().unwrap_or_default()
                                                    })
                                                    .collect()
                                            });
                                            let mut packed = packed.lock();
                                            let mut cached = 0usize;
                                            for (path, image) in missing.into_iter().zip(images) {
                                                if let Some(image) = image {
                                                    packed.insert(&path, icon_px, &image);
                                                    cached += 1;
                                                }
                                            }
                                            if cached > 0 {
                                                let (total, bytes) = packed.stats();
                                                log_warm.info(
                                                    "launchpad",
                                                    format!(
                                                        "后台预热启动台图标完成: 本次 {cached} 个，缓存 {total} 项/{:.1}KB",
                                                        bytes as f32 / 1024.0
                                                    ),
                                                );
                                            }
                                        });
                                }
                                WorkerCommand::ExtractWin11Icons(kinds) => {
                                    let icon_px = if *dpi_c.lock() >= 1.75 { 144 } else { 128 };
                                    let mut sent = false;
                                    for kind in kinds {
                                        let key = format!("win11:{kind}");
                                        if seen_c.lock().insert(key.clone()) {
                                            if let Some(bmp) = extract_win11_system_icon(&kind, icon_px) {
                                                let _ = ev_tx
                                                    .send(WorkerEvent::IconReady(key, Arc::new(bmp)));
                                                sent = true;
                                            }
                                        }
                                    }
                                    if sent {
                                        notify();
                                    }
                                }
                                WorkerCommand::InvalidateIcons(keys) => {
                                    let mut seen = seen_c.lock();
                                    for k in keys {
                                        seen.remove(&k);
                                    }
                                }
                                WorkerCommand::DiscoverRecommendedPins => {
                                    let pins = discover_recommended_pins();
                                    let _ = ev_tx.send(WorkerEvent::RecommendedPinsReady(pins));
                                    notify();
                                }
                                WorkerCommand::AutoDiscoverRelays => {
                                    let relays = discover_local_relays();
                                    let _ = ev_tx.send(WorkerEvent::RelaysDiscovered(relays));
                                    notify();
                                }
                                WorkerCommand::ToggleDesktopIcons => {
                                    let next = !get_desktop_icons_visible();
                                    set_desktop_icons_visible(next);
                                    let wall = current_wallpaper();
                                    let _ = ev_tx.send(WorkerEvent::OsEnvUpdated {
                                        dark_mode: is_os_dark_mode(),
                                        desktop_icons_visible: get_desktop_icons_visible(),
                                        current_wallpaper: wall,
                                    });
                                    notify();
                                }
                                WorkerCommand::ClearDdcCache => {
                                    brightness::clear_ddc_cache();
                                }
                                WorkerCommand::ApplyWallpaper(path) => {
                                    if apply_wallpaper(&path) {
                                        if let Some(bmp) =
                                            extract_wallpaper_thumb_bgra(&path, 260, 146)
                                        {
                                            let key = format!("wall:{}", path.to_ascii_lowercase());
                                            let _ = ev_tx
                                                .send(WorkerEvent::IconReady(key, Arc::new(bmp)));
                                        }
                                        let (mon, _) = get_primary_monitor_rects();
                                        let mw = mon.width().max(1280);
                                        let mh = mon.height().max(720);
                                        let blur_pct = cfg_c.lock().glass_blur;
                                        let sig = wallpaper_backdrop_sig(&path, mw, mh, blur_pct);
                                        if let Some(bg) = build_frosted_wallpaper_bgra_with_blur(&path, mw, mh, blur_pct) {
                                            *bsig_c.lock() = Some(sig);
                                            let _ = ev_tx
                                                .send(WorkerEvent::BackdropReady { blur: blur_pct, bmp: Arc::new(bg) });
                                        }
                                        let _ = ev_tx.send(WorkerEvent::WallpaperApplied(path));
                                        notify();
                                    }
                                }
                                WorkerCommand::DownloadWallpaper { id, url, target } => {
                                    if !macdesk_win32::wallhaven::is_allowed_image_url(&url) {
                                        let _ = ev_tx.send(WorkerEvent::WallpaperDownloadFailed {
                                            id,
                                            reason: "下载地址未通过 Wallhaven 域名校验".into(),
                                        });
                                        notify();
                                        continue;
                                    }
                                    let download_result = if Path::new(&target).exists() {
                                        Ok(0)
                                    } else {
                                        macdesk_win32::winhttp::http_download_to_file(
                                            &url,
                                            Path::new(&target),
                                            concat!("User-Agent: MacDesk/", env!("CARGO_PKG_VERSION"), "\r\n"),
                                            30_000,
                                        )
                                    };
                                    match download_result {
                                        Ok(_) if apply_wallpaper(&target) => {
                                            if let Some(bmp) =
                                                extract_wallpaper_thumb_bgra(&target, 260, 146)
                                            {
                                                let key = format!("wall:{}", target.to_ascii_lowercase());
                                                let _ = ev_tx.send(WorkerEvent::IconReady(
                                                    key,
                                                    Arc::new(bmp),
                                                ));
                                            }
                                            let (mon, _) = get_primary_monitor_rects();
                                            let mw = mon.width().max(1280);
                                            let mh = mon.height().max(720);
                                            let blur_pct = cfg_c.lock().glass_blur;
                                            if let Some(bg) = build_frosted_wallpaper_bgra_with_blur(
                                                &target, mw, mh, blur_pct,
                                            ) {
                                                let sig = wallpaper_backdrop_sig(
                                                    &target, mw, mh, blur_pct,
                                                );
                                                *bsig_c.lock() = Some(sig);
                                                let _ = ev_tx.send(WorkerEvent::BackdropReady {
                                                    blur: blur_pct,
                                                    bmp: Arc::new(bg),
                                                });
                                            }
                                            let _ = ev_tx.send(WorkerEvent::WallpaperApplied(target));
                                            notify();
                                        }
                                        Ok(_) => {
                                            let _ = ev_tx.send(WorkerEvent::WallpaperDownloadFailed {
                                                id,
                                                reason: "壁纸文件已下载，但 Windows 应用失败".into(),
                                            });
                                            notify();
                                        }
                                        Err(err) => {
                                            let _ = ev_tx.send(WorkerEvent::WallpaperDownloadFailed {
                                                id,
                                                reason: err.to_string(),
                                            });
                                            notify();
                                        }
                                    }
                                }
                                WorkerCommand::PickLocalWallpaper => {
                                    let ev_tx2 = ev_tx.clone();
                                    let bsig2 = bsig_c.clone();
                                    let cfg_2 = cfg_c.clone();
                                    let notify2 = notify_bg.clone();
                                    std::thread::spawn(move || {
                                        if let Some(picked) = pick_file_dialog(
                                            "选择桌面壁纸图片",
                                            "图片文件 (*.jpg;*.jpeg;*.png;*.bmp;*.webp)",
                                            "*.jpg;*.jpeg;*.png;*.bmp;*.webp",
                                        ) {
                                            if apply_wallpaper(&picked) {
                                                if let Some(bmp) =
                                                    extract_wallpaper_thumb_bgra(&picked, 260, 146)
                                                {
                                                    let key = format!(
                                                        "wall:{}",
                                                        picked.to_ascii_lowercase()
                                                    );
                                                    let _ = ev_tx2.send(WorkerEvent::IconReady(
                                                        key,
                                                        Arc::new(bmp),
                                                    ));
                                                }
                                                let (mon, _) = get_primary_monitor_rects();
                                                let mw = mon.width().max(1280);
                                                let mh = mon.height().max(720);
                                                let blur_pct = cfg_2.lock().glass_blur;
                                                let sig = wallpaper_backdrop_sig(&picked, mw, mh, blur_pct);
                                                if let Some(bg) =
                                                    build_frosted_wallpaper_bgra_with_blur(&picked, mw, mh, blur_pct)
                                                {
                                                    *bsig2.lock() = Some(sig);
                                                    let _ = ev_tx2.send(WorkerEvent::BackdropReady {
                                                        blur: blur_pct,
                                                        bmp: Arc::new(bg),
                                                    });
                                                }
                                                let _ = ev_tx2
                                                    .send(WorkerEvent::WallpaperApplied(picked));
                                                notify2();
                                            }
                                        }
                                    });
                                }
                                WorkerCommand::PickLiveWallpaper => {
                                    let ev_tx2 = ev_tx.clone();
                                    let cfg_2 = cfg_c.clone();
                                    let notify2 = notify_bg.clone();
                                    std::thread::spawn(move || {
                                        if let Some(picked) = pick_file_dialog(
                                            "选择动态壁纸（本地视频或 GIF）",
                                            "动态壁纸 (*.mp4;*.m4v;*.mov;*.gif)",
                                            "*.mp4;*.m4v;*.mov;*.gif",
                                        ) {
                                            let fit = cfg_2.lock().live_wallpaper.fit.clone();
                                            if macdesk_win32::live_wallpaper::apply_live_wallpaper(
                                                &picked, &fit,
                                            ) {
                                                let _ = ev_tx2.send(WorkerEvent::LiveWallpaperPicked(picked));
                                            } else {
                                                let _ = ev_tx2.send(WorkerEvent::LiveWallpaperFailed(
                                                    "无法播放所选文件（请选择本地 MP4/M4V/MOV 视频或 GIF 动图）"
                                                        .into(),
                                                ));
                                            }
                                            notify2();
                                        }
                                    });
                                }
                                WorkerCommand::PickCustomApp { launchpad } => {
                                    let ev_tx2 = ev_tx.clone();
                                    let notify2 = notify_bg.clone();
                                    std::thread::spawn(move || {
                                        if let Some(picked) = pick_file_dialog(
                                            if launchpad { "选择要添加到启动台的应用" } else { "选择要添加到程序坞的应用" },
                                            "应用程序 (*.exe;*.lnk)",
                                            "*.exe;*.lnk",
                                        ) {
                                            let event = if launchpad {
                                                WorkerEvent::PickedLaunchpadApp(picked)
                                            } else {
                                                WorkerEvent::PickedAppToPin(picked)
                                            };
                                            let _ = ev_tx2.send(event);
                                            notify2();
                                        }
                                    });
                                }
                                WorkerCommand::SetVolume(v) => {
                                    audio::set_master_volume(v);
                                    let _ = ev_tx.send(WorkerEvent::VolumeOsd {
                                        volume: v,
                                        muted: v == 0,
                                    });
                                    notify();
                                }
                                WorkerCommand::StepVolume(d) => {
                                    let (v, m) = audio::step_master_volume(d);
                                    let _ = ev_tx
                                        .send(WorkerEvent::VolumeOsd { volume: v, muted: m });
                                    notify();
                                }
                                WorkerCommand::ToggleMute => {
                                    let (v, m) = audio::toggle_master_mute();
                                    let _ = ev_tx
                                        .send(WorkerEvent::VolumeOsd { volume: v, muted: m });
                                    notify();
                                }
                                WorkerCommand::SetAudioDevice(id) => {
                                    audio::set_default_audio_device(&id);
                                    let st = audio::query_audio_state();
                                    let _ = ev_tx.send(WorkerEvent::AudioUpdated(Box::new(st)));
                                    notify();
                                }
                                WorkerCommand::SetAppVolume(key, vol) => {
                                    audio::set_app_session_volume(&key, vol, None);
                                }
                                WorkerCommand::SetAppMute(key, muted) => {
                                    audio::set_app_session_volume(&key, 0, Some(muted));
                                }
                                WorkerCommand::SetBrightness(b) => {
                                    shared_bri_c.store(b as i32, Ordering::Relaxed);
                                    *bri_written_c.lock() = Some(Instant::now());
                                    let _ = brightness::set_ddc_brightness(b);
                                    let _ =
                                        ev_tx.send(WorkerEvent::BrightnessOsd { brightness: b });
                                    notify();
                                }
                                WorkerCommand::PickMediaLyrics(track) => {
                                    let tx = ev_tx.clone();
                                    let notify = notify_bg.clone();
                                    std::thread::spawn(move || {
                                        use std::io::Read;
                                        if let Some(path) = pick_file_dialog("导入当前曲目的 LRC 歌词", "LRC 歌词 (*.lrc)", "*.lrc") {
                                            let result = (|| {
                                                let file = std::fs::File::open(path).map_err(|error| error.to_string())?;
                                                let mut text = String::new();
                                                file.take(1024 * 1024 + 1).read_to_string(&mut text)
                                                    .map_err(|_| "请选择 UTF-8 编码的 LRC 歌词".to_string())?;
                                                if text.len() > 1024 * 1024 {
                                                    return Err("歌词文件超过 1 MB".into());
                                                }
                                                macdesk_core::lyrics::Lyrics::parse(&text)
                                                    .ok_or_else(|| "没有找到带时间戳的歌词".into())
                                            })();
                                            let _ = tx.send(WorkerEvent::MediaLyricsLoaded { track, result });
                                            notify();
                                        }
                                    });
                                }
                                WorkerCommand::LoadCover(id, track) => {
                                    let tx = ev_tx.clone();
                                    let notify = notify_bg.clone();
                                    if std::thread::Builder::new().name("macdesk-cover".into()).spawn(move || {
                                        let _com = ComGuard::init(COINIT_MULTITHREADED);
                                        let pixels = media::track_cover(&track);
                                        let _ = tx.send(WorkerEvent::CoverReady(id, pixels));
                                        notify();
                                    }).is_err() {
                                        let _ = ev_tx.send(WorkerEvent::CoverReady(id, None));
                                        notify_bg();
                                    }
                                }
                                WorkerCommand::LookupMediaLyrics(track) => {
                                    let tx = ev_tx.clone();
                                    let notify = notify_bg.clone();
                                    std::thread::spawn(move || {
                                        let result = media::lookup_synced_lyrics(&track).unwrap_or_default();
                                        let _ = tx.send(WorkerEvent::MediaLyricsMatched(result));
                                        notify();
                                    });
                                }
                                WorkerCommand::SeekMedia(track, position) => {
                                    let tx = ev_tx.clone();
                                    let notify = notify_bg.clone();
                                    let _ = std::thread::Builder::new().name("macdesk-seek".into()).spawn(move || {
                                        let _com = ComGuard::init(COINIT_MULTITHREADED);
                                        let accepted = media::seek_track(&track, position) == Some(true);
                                        let _ = tx.send(WorkerEvent::SeekCompleted(track, accepted));
                                        notify();
                                    });
                                }
                                WorkerCommand::MediaCmd(act) => {
                                    media::media_control(act);
                                    unsafe {
                                        let _ = SetEvent(HANDLE(media_wake_raw as *mut _));
                                    }
                                }
                                WorkerCommand::LaunchApp { mode, path: p, args, monitor } => {
                                    let log = log_c.clone();
                                    let events = ev_tx.clone();
                                    let wake = notify_bg.clone();
                                    let name = macdesk_win32::util::friendly_app_name(&p, &p);
                                    macdesk_win32::launch::launch_async_on_monitor(
                                        mode,
                                        &p,
                                        &args,
                                        monitor,
                                        move |result| match result {
                                            Ok(outcome) => log.info(
                                                "launch",
                                                format!(
                                                    "启动成功: {} (pid={}, packaged={})",
                                                    outcome.target, outcome.pid, outcome.packaged
                                                ),
                                            ),
                                            Err(err) => {
                                                log.warn(
                                                    "launch",
                                                    format!("启动失败: {name}: {err:#}"),
                                                );
                                                let _ = events.send(WorkerEvent::AppLaunchFailed {
                                                    name,
                                                    reason: format!("{err:#}"),
                                                });
                                                wake();
                                            }
                                        },
                                    );
                                }
                                WorkerCommand::EmptyRecycleBin => {
                                    macdesk_win32::net_stats::empty_recycle_bin();
                                    spawn_recycle_query(
                                        recycle_in_flight_c.clone(),
                                        shared_rec_c.clone(),
                                        ev_tx.clone(),
                                        notify.clone(),
                                    );
                                    unsafe {
                                        let _ = SetEvent(HANDLE(hub_wake_raw as *mut _));
                                    }
                                }
                                WorkerCommand::SuppressOsd(hide) => {
                                    suppress_win10_native_osd(hide);
                                }
                                WorkerCommand::DismissNotif(id) => {
                                    let mut d = dismissed_c.lock();
                                    d.dismissed_ids.insert(id);
                                    d.cap_ids();
                                    if let Err(err) = d.save(&paths.dismissed) {
                                log_c.warn("notifications", format!("保存通知状态失败: {err}"));
                            }
                                }
                                WorkerCommand::ClearAllNotifs(max_id) => {
                                    let mut d = dismissed_c.lock();
                                    if max_id > d.cleared_before_id {
                                        d.cleared_before_id = max_id;
                                    }
                                    let cutoff = d.cleared_before_id;
                                    d.dismissed_ids.retain(|&id| id > cutoff);
                                    if let Err(err) = d.save(&paths.dismissed) {
                                log_c.warn("notifications", format!("保存通知状态失败: {err}"));
                            }
                                }
                                WorkerCommand::OpenNativeTray => {
                                    if open_native_system_tray(log_c.clone()) {
                                        log_c.info("tray", "Windows 原生托盘已展开");
                                    } else {
                                        log_c.warn("tray", "无法展开 Windows 原生托盘，请通过原生任务栏操作");
                                        let _ = ev_tx.send(WorkerEvent::TrayActionUnavailable("后台应用".into()));
                                        notify();
                                    }
                                }
                                WorkerCommand::ClickTrayItem { item, right_click, double_click, click_pos } => {
                                    if !macdesk_win32::traybridge::click_tray_item_ex_at(&item, right_click, double_click, click_pos) {
                                        log_c.warn("tray", format!("无法转发原生托盘操作: {}", item.title));
                                        let _ = ev_tx.send(WorkerEvent::TrayActionUnavailable(item.title));
                                        notify();
                                    }
                                }
                                WorkerCommand::HoverTrayItem { item, entered } => {
                                    let ok = macdesk_win32::traybridge::hover_tray_item(&item, entered);
                                    log_c.debug("tray", format!("hover entered={entered} ok={ok} title={} pid={} hwnd=0x{:x} uid={} cb=0x{:x} uver={}", item.title, item.pid, item.hwnd, item.uid, item.callback_msg, item.u_version));
                                }
                                WorkerCommand::PulseTrayHover { item } => {
                                    let _ = macdesk_win32::traybridge::pulse_tray_hover(&item);
                                }
                                WorkerCommand::InstallUpdate(request) => {
                                    if let Some(previous) = installer.take() {
                                        let _ = previous.join();
                                    }
                                    let id = request.id;
                                    let events = ev_tx.clone();
                                    let wake = notify_bg.clone();
                                    let log = log_c.clone();
                                    let task = std::thread::Builder::new()
                                        .name("macdesk-install".into())
                                        .spawn(move || {
                                            let result = install_update(request);
                                            match &result {
                                                Ok(exe) => log.info("updater", format!("更新文件已就位 {}", exe.display())),
                                                Err(e) => log.warn("updater", &e.error),
                                            }
                                            let _ = events.send(WorkerEvent::Update(UpdateEvent::Installed { id, result }));
                                            wake();
                                        });
                                    match task {
                                        Ok(handle) => installer = Some(handle),
                                        Err(err) => {
                                            let result = Err(InstallFailure {
                                                error: format!("无法启动安装线程（{err}）"),
                                                keep_package: true,
                                            });
                                            let _ = ev_tx.send(WorkerEvent::Update(UpdateEvent::Installed { id, result }));
                                            notify();
                                        }
                                    }
                                }
                                WorkerCommand::CheckUpdate { current_version } => {
                                    let ev_tx2 = ev_tx.clone();
                                    let log2 = log_c.clone();
                                    let notify2 = notify_bg.clone();
                                    std::thread::spawn(move || {
                                        log2.info("updater", format!("开始检查 GitHub 更新（当前 v{current_version}）"));
                                        let st = check_github_update(&current_version);
                                        if st.error.is_empty() {
                                            log2.info("updater", &st.status_text);
                                        } else {
                                            log2.warn(
                                                "updater",
                                                format!("更新检查失败: {}", st.error),
                                            );
                                        }
                                        let _ = ev_tx2
                                            .send(WorkerEvent::Update(UpdateEvent::Checked(Box::new(st))));
                                        notify2();
                                    });
                                }
                                WorkerCommand::DownloadUpdate { asset, mirror } => {
                            let dir = paths.updates.clone();
                                    let ev_tx2 = ev_tx.clone();
                                    let log2 = log_c.clone();
                                    let notify2 = notify_bg.clone();
                                    std::thread::spawn(move || {
                                        log2.info("updater", format!("开始下载更新包: {}", asset.name));
                                        let res = download_release_asset(&dir, &asset.url, &asset.name, &mirror, asset.sha256)
                                            .map(|p| p.to_string_lossy().to_string())
                                            .map_err(|e| e.to_string());
                                        match &res {
                                            Ok(p) => log2.info(
                                                "updater",
                                                format!("更新包下载完成: {p}"),
                                            ),
                                            Err(e) => log2.error(
                                                "updater",
                                                format!("更新包下载失败: {e}"),
                                            ),
                                        }
                                        let _ = ev_tx2.send(WorkerEvent::Update(UpdateEvent::Downloaded { asset, result: res }));
                                        notify2();
                                    });
                                }
                                WorkerCommand::SaveConfigDisk { dir, cfg } => {
                                    if let Err(err) = ConfigStore::save_config_to_dir(&dir, &cfg) {
                                        log_c.warn("config", format!("保存配置失败: {err:#}"));
                                    }
                                }
                                WorkerCommand::StartDockLivePreview { hwnd, pid } => {
                                    log_c.debug("preview", format!("启动 Dock 动态预览 hwnd={hwnd} pid={pid}"));
                                    if let Some(mut old) = dock_live.remove(&hwnd) {
                                        old.stop.store(true, Ordering::Relaxed);
                                        if let Some(join) = old.join.take() {
                                            let _ = join.join();
                                        }
                                    }
                                    if let Some(handle) = spawn_hidden_live(
                                        false,
                                        hwnd,
                                        pid,
                                        ev_tx.clone(),
                                        cfg_c.clone(),
                                        locked_c.clone(),
                                        fs_c.clone(),
                                        preview_stop.clone(),
                                        Some(preview_cache_c.clone()),
                                    ) {
                                        dock_live.insert(hwnd, handle);
                                    }
                                }
                                WorkerCommand::StopDockLivePreview(hwnd) => {
                                    if let Some(mut handle) = dock_live.remove(&hwnd) {
                                        handle.stop.store(true, Ordering::Relaxed);
                                        if let Some(join) = handle.join.take() {
                                            let _ = join.join();
                                        }
                                    }
                                    let _ = macdesk_win32::window_preview::settle_offscreen_preview(hwnd);
                                }
                                WorkerCommand::StartStageHiddenLive { hwnd, pid } => {
                                    log_c.debug("preview", format!("启动台前隐藏动态抓帧 hwnd={hwnd} pid={pid}"));
                                    if let Some(mut old) = stage_hidden_live.remove(&hwnd) {
                                        old.stop.store(true, Ordering::Relaxed);
                                        if let Some(join) = old.join.take() {
                                            let _ = join.join();
                                        }
                                    }
                                    if let Some(handle) = spawn_hidden_live(
                                        true,
                                        hwnd,
                                        pid,
                                        ev_tx.clone(),
                                        cfg_c.clone(),
                                        locked_c.clone(),
                                        fs_c.clone(),
                                        preview_stop.clone(),
                                        None,
                                    ) {
                                        stage_hidden_live.insert(hwnd, handle);
                                    } else {
                                        let _ = ev_tx.send(WorkerEvent::StageHiddenLiveEnded { hwnd, pid });
                                    }
                                }
                                WorkerCommand::StopStageHiddenLive(hwnd) => {
                                    if let Some(mut handle) = stage_hidden_live.remove(&hwnd) {
                                        handle.stop.store(true, Ordering::Relaxed);
                                        if let Some(join) = handle.join.take() {
                                            let _ = join.join();
                                        }
                                    }
                                    let _ = macdesk_win32::window_preview::settle_offscreen_preview(hwnd);
                                }
                                WorkerCommand::RequestWindowPreview(hwnd) | WorkerCommand::RequestStagePreview(hwnd, _) => {
                                    let stage = match cmd {
                                        WorkerCommand::RequestStagePreview(_, request) => Some(request),
                                        _ => None,
                                    };
                                    if locked_c.load(Ordering::Relaxed) || fs_c.load(Ordering::Relaxed) || !cfg_c.lock().dock.minimized_preview {
                                        continue;
                                    }
                                    let cached = preview_cache_c.lock().get(hwnd);
                                    if let Some(bmp) = cached {
                                        if !macdesk_win32::windows::is_window_minimized(hwnd) {
                                            continue;
                                        }
                                        let upgrade = stage.as_ref().is_some_and(|r|
                                            r.bounds.0 > bmp.width && r.bounds.1 > bmp.height);
                                        PREVIEW_HITS.fetch_add(1, Ordering::Relaxed);
                                        let _ = ev_tx.send(WorkerEvent::WindowPreviewReady { hwnd, bmp });
                                        notify();
                                        if !upgrade { continue; }
                                    }
                                    if let Some(slot) = PreviewSlot::reserve_for(&preview_capture_inflight, hwnd, stage) {
                                        // PrintWindow fallback is intentionally off the shared
                                        // worker: a single unresponsive Electron window must
                                        // never stall app launches, tray clicks or previews.
                                        let cache = preview_cache_c.clone();
                                        let ev = ev_tx.clone();
                                        let notify = notify_preview.clone();
                                        let config = cfg_c.clone();
                                        let locked = locked_c.clone();
                                        let fullscreen = fs_c.clone();
                                        let generation = cache.lock().generation;
                                        let stopping = preview_stop.clone();
                                        std::thread::Builder::new()
                                            .name("macdesk-preview-fallback".into())
                                            .spawn(move || {
                                                let mut slot = slot;
                                                loop {
                                                    let hwnd = slot.hwnd;
                                                    if stopping.load(Ordering::Relaxed) || locked.load(Ordering::Relaxed) || fullscreen.load(Ordering::Relaxed)
                                                        || !config.lock().dock.minimized_preview
                                                    {
                                                        let mut jobs = slot.jobs.lock();
                                                        jobs.pending.clear();
                                                        jobs.stage_pending.clear();
                                                        break;
                                                    }
                                                    let owner = macdesk_win32::windows::window_process_id(hwnd);
                                                    let minimized = macdesk_win32::windows::is_window_minimized(hwnd);
                                                    if let Some(request) = slot.stage.as_ref() {
                                                        if minimized && request.pid == owner && Arc::strong_count(request) > 1 {
                                                            let start = Instant::now();
                                                            // Fork v1.8.3 / PR28: minimized cards are cold-captured
                                                            // once at the card aspect, then the window is restored
                                                            // to its minimized placement. No persistent restore.
                                                            let aspect = request.bounds.0 as f32
                                                                / request.bounds.1.max(1) as f32;
                                                            let frame = macdesk_win32::window_preview::capture_minimized_window_preview(
                                                                hwnd,
                                                                aspect,
                                                            )
                                                            .or_else(|| {
                                                                macdesk_win32::window_preview::capture_window_print_fit(
                                                                    hwnd,
                                                                    request.bounds,
                                                                )
                                                            });
                                                            FALLBACK_US.fetch_add(start.elapsed().as_micros() as u64, Ordering::Relaxed);
                                                            FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
                                                            if let Some(frame) = frame.filter(|_| {
                                                                Arc::strong_count(request) > 1 && generation == cache.lock().generation
                                                                    && !locked.load(Ordering::Relaxed) && !fullscreen.load(Ordering::Relaxed)
                                                                    && macdesk_win32::windows::window_belongs_to_process(hwnd, owner)
                                                                    && macdesk_win32::windows::is_window_minimized(hwnd)
                                                            }) {
                                                                let _ = ev.send(WorkerEvent::StageFrame {
                                                                    hwnd, request: request.clone(), bmp: Arc::new(frame),
                                                                });
                                                                notify();
                                                            }
                                                        }
                                                        if !slot.advance() { break; }
                                                        continue;
                                                    }
                                                    let cached = cache.lock().get(hwnd);
                                                    let bmp = cached.or_else(|| {
                                                        let start = Instant::now();
                                                        // While DWM displays a live preview, seed a missing
                                                        // last-good frame off the UI and event threads.
                                                        let result = if minimized {
                                                            capture_window_print(hwnd)
                                                        } else {
                                                            macdesk_win32::window_preview::capture_visible_window_print(hwnd)
                                                        };
                                                        FALLBACK_US.fetch_add(start.elapsed().as_micros() as u64, Ordering::Relaxed);
                                                        FALLBACK_COUNT.fetch_add(1, Ordering::Relaxed);
                                                        let frame = result?;
                                                        if !macdesk_win32::windows::window_belongs_to_process(hwnd, owner)
                                                            || (minimized && !macdesk_win32::windows::is_window_minimized(hwnd))
                                                        {
                                                            return None;
                                                        }
                                                        let mut current = cache.lock();
                                                        if generation != current.generation || fullscreen.load(Ordering::Relaxed)
                                                            || locked.load(Ordering::Relaxed) || !config.lock().dock.minimized_preview {
                                                            return None;
                                                        }
                                                        if let Some(newer) = current.get(hwnd) {
                                                            return Some(newer);
                                                        }
                                                        let bmp = Arc::new(frame);
                                                        current.insert(hwnd, bmp.clone());
                                                        Some(bmp)
                                                    });
                                                    if let Some(bmp) = bmp.filter(|_| macdesk_win32::windows::is_window_minimized(hwnd)) {
                                                        let _ = ev.send(WorkerEvent::WindowPreviewReady { hwnd, bmp });
                                                        notify();
                                                    }
                                                    if !slot.advance() {
                                                        break;
                                                    }
                                                }
                                            })
                                            .ok();
                                    }
                                }
                                WorkerCommand::UpdateConfig(c) => {
                                    let was_enabled = cfg_c.lock().dock.minimized_preview;
                                    let was_live = cfg_c.lock().dock.experimental_live_minimized;
                                    let was_stage_live = cfg_c.lock().stage_wall.experimental_live_previews;
                                    *cfg_c.lock() = Arc::new(*c);
                                    let now_enabled = cfg_c.lock().dock.minimized_preview;
                                    let now_live = cfg_c.lock().dock.experimental_live_minimized;
                                    let now_stage_live = cfg_c.lock().stage_wall.experimental_live_previews;
                                    if was_live && !now_live {
                                        for (_, mut handle) in dock_live.drain() {
                                            handle.stop.store(true, Ordering::Relaxed);
                                            if let Some(join) = handle.join.take() {
                                                let _ = join.join();
                                            }
                                        }
                                    }
                                    if was_stage_live && !now_stage_live {
                                        for (_, mut handle) in stage_hidden_live.drain() {
                                            handle.stop.store(true, Ordering::Relaxed);
                                            if let Some(join) = handle.join.take() {
                                                let _ = join.join();
                                            }
                                        }
                                    }
                                    if was_enabled && !now_enabled {
                                        preview_capture_inflight.lock().pending.clear();
                                        preview_capture_inflight.lock().stage_pending.clear();
                                        preview_cache_c.lock().clear();
                                        let _ = ev_tx.send(WorkerEvent::WindowPreviewsCleared);
                                        notify_bg();
                                    }
                                    unsafe {
                                        let _ = SetEvent(HANDLE(hub_wake_raw as *mut _));
                                    }
                                }
                                WorkerCommand::RebuildBackdrop(blur_pct) => {
                                    let wall = current_wallpaper();
                                    let (mon, _) = get_primary_monitor_rects();
                                    let mw = mon.width().max(1280);
                                    let mh = mon.height().max(720);
                                    let sig = wallpaper_backdrop_sig(&wall, mw, mh, blur_pct);
                                    if bsig_c.lock().as_ref() != Some(&sig) {
                                        log_c.debug("perf", format!("重建壁纸模糊: {blur_pct}%"));
                                        if let Some(bmp) = build_frosted_wallpaper_bgra_with_blur(&wall, mw, mh, blur_pct) {
                                            *bsig_c.lock() = Some(sig);
                                            let _ = ev_tx.send(WorkerEvent::BackdropReady { blur: blur_pct, bmp: Arc::new(bmp) });
                                            notify();
                                        }
                                    }
                                }
                                WorkerCommand::FetchWeather { key, city } => {
                                    let ev_tx2 = ev_tx.clone();
                                    let notify2 = notify_bg.clone();
                                    std::thread::spawn(move || {
                                        let weather = fetch_weather_for_city(&city);
                                        let _ = ev_tx2.send(WorkerEvent::WeatherUpdated {
                                            key,
                                            weather: Box::new(weather),
                                        });
                                        notify2();
                                    });
                                }
                                WorkerCommand::RefreshRelays => {
                                    let ai_cfg = cfg_c.lock().ai_quota.clone();
                                    let enabled_relays: Vec<_> = ai_cfg
                                        .relays
                                        .iter()
                                        .filter(|r| r.enabled)
                                        .cloned()
                                        .collect();
                                    if enabled_relays.is_empty() {
                                        let _ = ev_tx.send(WorkerEvent::RelaysUpdated(Vec::new()));
                                        notify();
                                    } else {
                                        let ev_r = ev_tx.clone();
                                        let notify_r = notify_bg.clone();
                                        let show_used = ai_cfg.show_used_pct;
                                        let low_thr = ai_cfg.low_threshold;
                                        std::thread::spawn(move || {
                                            let results: Vec<AiProviderQuota> = enabled_relays
                                                .iter()
                                                .map(|r| query_relay_quota(r, show_used, low_thr))
                                                .collect();
                                            let _ = ev_r.send(WorkerEvent::RelaysUpdated(results));
                                            notify_r();
                                        });
                                    }
                                }
                                WorkerCommand::RefreshPeripherals => {
                                    spawn_peripheral_query(
                                        peripherals_in_flight_c.clone(),
                                        ev_tx.clone(),
                                        notify.clone(),
                                    );
                                }
                            }
                        }
                    }
                })
            {
                threads.push(h);
            }
        }

        // Thread 2: Unified OS Event-Driven Hub (`WaitForMultipleObjects`)
        // Replaces 450ms EnumWindows + 1.2s registry/recycle/audio/media + 4s WPN copy/AI/tray/downloads
        // + 30s catalog/wallpaper polling with true OS kernel push events!
        {
            let stop_h = stop.clone();
            let shared_bri_h = shared_brightness.clone();
            let shared_rec_h = shared_recycle.clone();
            let recycle_in_flight_h = recycle_in_flight.clone();
            let peripherals_in_flight_h = peripherals_in_flight.clone();
            let ev_tx_h = event_tx.clone();
            let hwnds_h = own_hwnds.clone();
            let dismissed_h = dismissed_notifs.clone();
            let seen_h = seen_icons.clone();
            let cfg_h = cfg_shared.clone();
            let preview_cache_h = window_previews.clone();
            let preview_jobs_h = preview_jobs.clone();
            let dpi_h = shared_dpi.clone();
            let bsig_h = backdrop_sig.clone();
            let locked_h = session_locked.clone();
            let fs_h = fullscreen_active.clone();
            let notify_h = make_notify();
            let notify_h_bg = make_notify();

            if let Ok(h) = std::thread::Builder::new()
                .name("macdesk-event-hub".into())
                .spawn(move || {
                    // MTA ensures WinRT SMTC callbacks & `.join()` never deadlock on a non-pumping STA.
                    let _com = ComGuard::init(COINIT_MULTITHREADED);
                    // Run background telemetry / icon / probe hub at BELOW_NORMAL priority so it
                    // NEVER competes with user input, DWM, Explorer, or foreground apps on boot!
                    unsafe {
                        let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_BELOW_NORMAL);
                    }
                    let hub_boot = Instant::now();

                    // Start zero-CPU SetWinEventHook for desktop window changes
                    let win_hook_handle =
                        spawn_desktop_window_event_hook(HANDLE(win_wake_raw as *mut _));

                    let mut privacy_watcher = PrivacyRegWatcher::new();
                    let mut notif_watcher = NotificationDirWatcher::new();
                    let mut media_watcher: Option<MediaWatcher> = None;
                    let mut stats_sampler = StatsSampler::default();
                    let mut ai_collector = AiQuotaCollector::default();
                    let mut wpn_stamp: Option<WpnDbStamp> = None;

                    // ---- Stage 1 (t = 0ms): Instant lightweight shell hydration ONLY ----
                    // Heavy WinRT SMTC, SQLite notifications, RecycleBin, AI Quota disk scans, and
                    // Proxy HTTP probes are staggered cleanly at +450ms / +1050ms to keep boot buttery smooth!
                    let init_cfg = Arc::clone(&cfg_h.lock());
                    let init_wall = current_wallpaper();
                    let _ = ev_tx_h.send(WorkerEvent::OsEnvUpdated {
                        dark_mode: is_os_dark_mode(),
                        desktop_icons_visible: get_desktop_icons_visible(),
                        current_wallpaper: init_wall.clone(),
                    });
                    let mut last_stats = stats_sampler.sample_with_recycle(-1, 0);
                    let _ = ev_tx_h.send(WorkerEvent::StatsUpdated(last_stats.clone()));
                    notify_h();

                    // Build Gaussian-blurred vibrant wallpaper backdrop on background thread (~2ms!)
                    let (mon_rect_h, _) = get_primary_monitor_rects();
                    let mw = mon_rect_h.width().max(1280);
                    let mh = mon_rect_h.height().max(720);
                    let init_blur = init_cfg.glass_blur;
                    let init_sig = wallpaper_backdrop_sig(&init_wall, mw, mh, init_blur);
                    if let Some(bg_bmp) =
                        crate::shell_batch::initial_backdrop(&init_wall, mw, mh, init_blur)
                    {
                        *bsig_h.lock() = Some(init_sig);
                        let _ = ev_tx_h.send(WorkerEvent::BackdropReady { blur: init_blur, bmp: Arc::new(bg_bmp) });
                        notify_h();
                    }

                    // Stream pinned Dock icons in micro-batches so Dock looks alive immediately
                    let init_icon_px = if *dpi_h.lock() >= 1.75 { 144 } else { 112 };
                    let mut pin_sent = 0usize;
                    let paths: Vec<_> = init_cfg.pins.iter()
                        .filter(|pin| !pin.path.is_empty() && seen_h.lock().insert(pin.path.clone()))
                        .map(|pin| pin.path.clone()).collect();
                    let images = crate::shell_batch::icons(&paths, init_icon_px);
                    for (path, image) in paths.into_iter().zip(images) {
                        if let Some(bmp) = image {
                            let _ = ev_tx_h.send(WorkerEvent::IconReady(path, Arc::new(bmp)));
                            pin_sent += 1;
                            if pin_sent % 4 == 0 {
                                notify_h();
                            }
                        } else {
                            seen_h.lock().remove(&path);
                        }
                    }
                    if pin_sent % 4 != 0 {
                        notify_h();
                    }

                    let mut last_media = MediaState::default();
                    let mut last_privacy = (false, false);
                    let last_proxy: Arc<Mutex<Option<ProxyStatus>>> = Arc::new(Mutex::new(None));
                    let proxy_in_flight = Arc::new(AtomicBool::new(false));
                    let proxy_fail_streak = Arc::new(AtomicU64::new(0));
                    let mut stage2_done = false;
                    let mut stage3_done = false;

                    // Lazily bound failed icon extraction retries (max 2 retries with 15s cooldown)
                    // so elevated/UWP/game windows without icons NEVER cause an infinite disk/WM_GETICON
                    // extraction storm on every window title/focus event!
                    let mut icon_fail_retries: HashMap<String, (u8, Instant)> = HashMap::new();
                    let mut last_win_sig: u64 = 0;
                    let mut chat_icons = crate::wechat::TrayBlink::default();
                    let mut chat_checked = Instant::now();
                    let mut unchanged_scans = 0u8;
                    // DWM keeps freshly shown windows cloaked for a few hundred ms and clears
                    // the flag without a shell event; a scan that hit one asks for another
                    // (bounded) instead of quietly dropping the app from the Dock.
                    let mut cloak_rescan = CloakRescan::default();
                    let mut last_fg_geom = foreground_window_geom_sig();
                    let mut last_fg_probe_at = Instant::now() - Duration::from_secs(1);
                    let mut win_dirty = true;
                    let mut win_dirty_since = Instant::now() - Duration::from_secs(1);
                    // hwnd -> earliest time to snapshot its visible last frame (after the
                    // foreground/minimize animation has settled).
                    let mut pending_previews: HashMap<isize, Instant> = HashMap::new();
                    // Rolling last-visible-frame capture. MINIMIZESTART fires after the window
                    // is already iconic, so a good preview must be captured while it is visible.
                    // Only the foreground window is refreshed periodically: it is guaranteed
                    // visible and topmost (so a screen snapshot is accurate). Background windows
                    // are captured when they come to the front; live non-minimized previews use
                    // DWM thumbnails, so their cached last frame only matters once minimized.
                    let mut next_preview_capture: Option<Instant> = None;
                    let mut unchanged_frames = 0u8;
                    let mut preview_idle = false;
                    let mut preview_fg = 0isize;
                    let mut last_window_scan_at =
                        Instant::now() - WINDOW_SCAN_FALLBACK_INTERVAL;
                    let mut notif_dirty = false;
                    let mut notif_dirty_since = Instant::now();
                    let mut last_stats_at = Instant::now();
                    let mut last_proxy_at = Instant::now();
                    let mut last_periph_at = Instant::now();
                    let mut last_relay_at: Option<Instant> = None;
                    let mut last_recycle_at = Instant::now();
                    let mut weather_fetched_at: HashMap<String, Instant> = HashMap::new();
                    let mut handles: Vec<HANDLE> = Vec::with_capacity(8);

                    while !stop_h.load(Ordering::Relaxed) {
                        let cfg = Arc::clone(&cfg_h.lock());
                        let is_locked = locked_h.load(Ordering::Relaxed);
                        if !cfg.dock.minimized_preview || is_locked || fs_h.load(Ordering::Relaxed) {
                            unchanged_frames = 0;
                            pending_previews.clear();
                        }
                        let is_fullscreen = fs_h.load(Ordering::Relaxed);
                        let need_live_stats = needs_live_stats(&cfg, is_locked);
                        let stats_interval_ms: u64 = if is_fullscreen { 5_000 } else { 1_500 };
                        let probe_interval = foreground_probe_interval_ms(&cfg, is_locked, is_fullscreen);

                        // Rebuild wait-handle array (max 7 kernel handles) so dead watchers are cleanly dropped
                        handles.clear();
                        handles.push(HANDLE(stop_event_raw as *mut _)); // idx 0: stop
                        handles.push(HANDLE(win_wake_raw as *mut _)); // idx 1: window hook
                        handles.push(HANDLE(hub_wake_raw as *mut _)); // idx 2: manual/config wake
                        handles.push(HANDLE(media_wake_raw as *mut _)); // idx 3: SMTC event
                        let privacy_start = handles.len() as u32;
                        if let Some(ref pw) = privacy_watcher {
                            for h in pw.event_handles() {
                                handles.push(h);
                            }
                        }
                        let privacy_end = handles.len() as u32;
                        let notif_idx = if let Some(ref nw) = notif_watcher {
                            let idx = handles.len() as u32;
                            handles.push(nw.handle());
                            Some(idx)
                        } else {
                            None
                        };

                        // Compute exact minimum wait timeout so the thread sleeps deeply when idle or locked!
                        let mut timeout_ms: u32 = if is_locked {
                            30_000
                        } else if win_dirty {
                            let rem = Duration::from_millis(75)
                                .saturating_sub(win_dirty_since.elapsed());
                            rem.as_millis().min(75) as u32
                        } else if notif_dirty {
                            let rem = Duration::from_millis(300)
                                .saturating_sub(notif_dirty_since.elapsed());
                            rem.as_millis().min(300) as u32
                        } else if need_live_stats {
                            let rem = Duration::from_millis(stats_interval_ms)
                                .saturating_sub(last_stats_at.elapsed());
                            rem.as_millis().clamp(50, stats_interval_ms as u128) as u32
                        } else {
                            15_000
                        };
                        let fallback = scan_fallback(unchanged_scans,
                            win_hook_handle.as_ref().is_some_and(|handle| !handle.is_finished()));
                        if !is_locked && !win_dirty {
                            let rem = fallback
                                .saturating_sub(last_window_scan_at.elapsed());
                            timeout_ms = timeout_ms.min(
                                rem.as_millis()
                                    .clamp(1, fallback.as_millis())
                                    as u32,
                            );
                        }
                        if let Some(interval) = probe_interval {
                            let remaining = Duration::from_millis(interval)
                                .saturating_sub(last_fg_probe_at.elapsed());
                            timeout_ms = timeout_ms.min(remaining.as_millis().clamp(1, interval as u128) as u32);
                        }
                        for due in pending_previews.values() {
                            let rem = due.saturating_duration_since(Instant::now());
                            timeout_ms = timeout_ms.min(rem.as_millis().clamp(1, 1000) as u32);
                        }
                        if !is_locked && !is_fullscreen && cfg.dock.minimized_preview {
                            let at = *next_preview_capture
                                .get_or_insert_with(|| Instant::now());
                            let rem = at.saturating_duration_since(Instant::now());
                            // Detect resumed input cheaply, without grabbing screen pixels.
                            let cap = if preview_idle { PREVIEW_ROLL_INTERVAL.as_millis() } else { 1000 };
                            timeout_ms = timeout_ms.min(rem.as_millis().clamp(1, cap) as u32);
                        } else {
                            next_preview_capture = None;
                            preview_idle = false;
                        }
                        if !is_locked {
                            if !stage2_done {
                                let rem =
                                    Duration::from_millis(450).saturating_sub(hub_boot.elapsed());
                                timeout_ms = timeout_ms.min(rem.as_millis().clamp(15, 450) as u32);
                            } else if !stage3_done {
                                let rem =
                                    Duration::from_millis(1050).saturating_sub(hub_boot.elapsed());
                                timeout_ms = timeout_ms.min(rem.as_millis().clamp(15, 1050) as u32);
                            }
                        }

                        let wait = unsafe { WaitForMultipleObjects(&handles, false, timeout_ms) };
                        let idx = wait.0.wrapping_sub(WAIT_OBJECT_0.0);
                        if idx == 0 || stop_h.load(Ordering::Relaxed) {
                            break;
                        }
                        // Reuse existing hub wakeups only. No new timer or Explorer scans.
                        if chat_checked.elapsed() >= Duration::from_millis(200) {
                            chat_checked = Instant::now();
                            if !is_locked && !is_fullscreen && cfg.notifications.enabled
                                && cfg.notifications.island_alert && !cfg.notifications.dnd
                                && cfg.tray.hook_enabled && cfg.island.enabled && cfg.island.notif_badge
                                && cfg.island.modules.notif.enabled && cfg.island.modules.notif.display == "compact"
                                && macdesk_win32::trayhook::dll_loaded()
                            {
                                if let Some(pid) = chat_icons.changed() {
                                    let _ = ev_tx_h.send(WorkerEvent::WechatFlash(pid));
                                    notify_h();
                                }
                            } else {
                                chat_icons = Default::default();
                            }
                        }
                        // ---- Minimized-window last-frame previews (opt-out in Dock settings) ----
                        let window_events = take_desktop_window_events();
                        if window_events
                            .iter()
                            .any(|(event, _)| *event == EVENT_SYSTEM_MOVESIZEEND)
                        {
                            let _ = ev_tx_h.send(WorkerEvent::WindowDragEnded);
                            notify_h();
                            if !win_dirty {
                                win_dirty = true;
                                win_dirty_since = Instant::now() - Duration::from_millis(75);
                            }
                        }
                        let preview_enabled = !locked_h.load(Ordering::Relaxed)
                            && !fs_h.load(Ordering::Relaxed) && cfg_h.lock().dock.minimized_preview;
                        if preview_enabled {
                            let now = Instant::now();
                            // Rolling capture of the foreground app while it is visible. This is
                            // the frame later shown after that window is minimized.
                            let due = next_preview_capture.is_some_and(|at| now >= at);
                            let idle_ms = if due || preview_idle { session_input_idle_ms() } else { 0 };
                            let resumed = preview_idle && idle_ms < 5_000;
                            if due || resumed {
                                let fg = foreground_window_hwnd();
                                if resumed || fg != preview_fg {
                                    preview_fg = fg;
                                    unchanged_frames = 0;
                                }
                                let mut unchanged = false;
                                if fg != 0
                                    && !hwnds_h.lock().contains(&fg)
                                    && !preview_jobs_h.lock().active.contains(&fg)
                                {
                                    unchanged = update_visible_preview(&preview_cache_h, fg) == Some(false);
                                }
                                unchanged_frames = if unchanged { unchanged_frames.saturating_add(1) } else { 0 };
                                let interval = preview_interval(unchanged_frames, idle_ms);
                                preview_idle = interval == IDLE_PREVIEW_INTERVAL;
                                next_preview_capture = Some(Instant::now() + interval);
                            }
                            for (event, hwnd) in window_events {
                                if hwnd == 0 {
                                    continue;
                                }
                                if matches!(event, EVENT_SYSTEM_FOREGROUND | EVENT_SYSTEM_MOVESIZEEND | EVENT_SYSTEM_MINIMIZEEND) {
                                    unchanged_frames = 0;
                                    preview_idle = false;
                                    next_preview_capture = Some(now + PREVIEW_ROLL_INTERVAL);
                                }
                                match event {
                                    EVENT_SYSTEM_FOREGROUND => {
                                        // Grab the freshly focused window right away (non-blocking
                                        // BitBlt), in case it is minimized again before the 350ms
                                        // rolling tick or the 180ms debounce fires.
                                        if !hwnds_h.lock().contains(&hwnd)
                                            && !preview_jobs_h.lock().active.contains(&hwnd)
                                        {
                                            let _ = update_visible_preview(&preview_cache_h, hwnd);
                                        }
                                        pending_previews
                                            .insert(hwnd, now + Duration::from_millis(180));
                                    }
                                    EVENT_SYSTEM_MOVESIZEEND => {
                                        pending_previews
                                            .insert(hwnd, now + Duration::from_millis(140));
                                    }
                                    EVENT_SYSTEM_MINIMIZEEND => {
                                        pending_previews
                                            .insert(hwnd, now + Duration::from_millis(200));
                                    }
                                    EVENT_SYSTEM_MINIMIZESTART => {
                                        pending_previews.remove(&hwnd);
                                        // The OS already made the window iconic before this event
                                        // arrives, so a capture here would only yield the title
                                        // strip. The rolling visible-frame capture above (or the
                                        // foreground/move-end snapshot) already holds the last good
                                        // frame in the cache.
                                    }
                                    _ => {}
                                }
                            }
                            let due: Vec<isize> = pending_previews
                                .iter()
                                .filter(|(_, at)| **at <= now)
                                .map(|(hwnd, _)| *hwnd)
                                .collect();
                            for hwnd in due {
                                pending_previews.remove(&hwnd);
                                // A PR28 cold capture briefly restores the minimized window
                                // beneath the topmost cockpit; BitBlt here would cache the
                                // cockpit instead of the app.
                                if preview_jobs_h.lock().active.contains(&hwnd) {
                                    continue;
                                }
                                if !Arc::clone(&cfg_h.lock()).dock.minimized_preview {
                                    break;
                                }
                                let _ = update_visible_preview(&preview_cache_h, hwnd);
                            }
                            // Bound the pending set if events arrive for many short-lived windows.
                            if pending_previews.len() > 64 {
                                pending_previews.clear();
                            }
                        }
                        if !is_locked
                            && last_window_scan_at.elapsed() >= fallback
                            && !win_dirty
                        {
                            win_dirty = true;
                            win_dirty_since = Instant::now() - Duration::from_millis(75);
                        }
                        if idx == 1 {
                            if let Some(pid) = macdesk_win32::windows::take_wechat_flash() {
                                if !is_locked && !is_fullscreen && !cfg.notifications.dnd {
                                    let _ = ev_tx_h.send(WorkerEvent::WechatFlash(pid));
                                    notify_h();
                                }
                            }
                            if !win_dirty {
                                win_dirty = true;
                                win_dirty_since = Instant::now();
                            }
                        } else if idx == 2 {
                            win_dirty = true;
                            win_dirty_since = Instant::now() - Duration::from_millis(75);
                            // Config/manual wake: check new pins & brightness immediately
                            let dpi_s = (*dpi_h.lock()).max(0.5);
                            let pin_px = if dpi_s >= 1.75 { 144 } else { 112 };
                            for pin in &cfg.pins {
                                if !pin.path.is_empty() && seen_h.lock().insert(pin.path.clone()) {
                                    if let Some(bmp) = extract_icon_bgra(&pin.path, pin_px) {
                                        let _ = ev_tx_h.send(WorkerEvent::IconReady(
                                            pin.path.clone(),
                                            Arc::new(bmp),
                                        ));
                                        notify_h();
                                    } else {
                                        seen_h.lock().remove(&pin.path);
                                    }
                                }
                            }
                            let cur_bri = shared_bri_h.load(Ordering::Relaxed);
                            let cur_rec = shared_rec_h.load(Ordering::Relaxed);
                            if cur_bri != last_stats.brightness
                                || cur_rec != last_stats.recycle_count
                            {
                                last_stats.brightness = cur_bri;
                                last_stats.recycle_count = cur_rec;
                                let _ = ev_tx_h.send(WorkerEvent::StatsUpdated(last_stats.clone()));
                                notify_h();
                            }
                        } else if idx == 3 {
                            if let Some(ref mut mw) = media_watcher {
                                let m = mw.read_state();
                                if m.active != last_media.active
                                    || m.playing != last_media.playing
                                    || m.kind != last_media.kind
                                    || m.title != last_media.title
                                    || m.artist != last_media.artist
                                    || m.app_name != last_media.app_name
                                    || (m.pos_sec - last_media.pos_sec).abs() >= 0.1
                                    || m.seekable != last_media.seekable
                                    || m.dur_sec != last_media.dur_sec
                                {
                                    last_media = m.clone();
                                    let _ = ev_tx_h.send(WorkerEvent::MediaUpdated(Box::new(m)));
                                    notify_h();
                                }
                            }
                        } else if idx >= privacy_start && idx < privacy_end {
                            let fired = handles[idx as usize];
                            if let Some(ref mut pw) = privacy_watcher {
                                if !pw.rearm_handle(fired) && pw.event_handles().is_empty() {
                                    privacy_watcher = None;
                                }
                            }
                            let p = check_privacy_in_use();
                            if p != last_privacy {
                                last_privacy = p;
                                let _ = ev_tx_h.send(WorkerEvent::PrivacyUpdated {
                                    mic: p.0,
                                    cam: p.1,
                                });
                                notify_h();
                            }
                        } else if notif_idx == Some(idx) {
                            let keep = notif_watcher
                                .as_ref()
                                .is_some_and(|nw| nw.rearm());
                            if !keep {
                                // Stop waiting on a dead FindFirstChangeNotification handle (prevents 100% spin!)
                                notif_watcher = None;
                            }
                            if !notif_dirty {
                                notif_dirty = true;
                                notif_dirty_since = Instant::now();
                            }
                        }

                        // While Windows session is locked, skip all active desktop polling/probes.
                        if locked_h.load(Ordering::Relaxed) {
                            continue;
                        }

                        if probe_interval.is_some_and(|interval| last_fg_probe_at.elapsed() >= Duration::from_millis(interval)) {
                            last_fg_probe_at = Instant::now();
                            let geometry = foreground_window_geom_sig();
                            if geometry != last_fg_geom {
                                last_fg_geom = geometry;
                                if !win_dirty {
                                    win_dirty = true;
                                    win_dirty_since = Instant::now() - Duration::from_millis(75);
                                }
                            }
                        }

                        // Staggered Stage 2 (+450ms): WinRT SMTC, Privacy, WPN notifications, Recycle Bin
                        if !stage2_done && hub_boot.elapsed() >= Duration::from_millis(450) {
                            stage2_done = true;
                            media_watcher = MediaWatcher::new(HANDLE(media_wake_raw as *mut _));
                            if let Some(ref mut mw) = media_watcher {
                                let m = mw.read_state();
                                if m.active {
                                    last_media = m.clone();
                                    let _ = ev_tx_h.send(WorkerEvent::MediaUpdated(Box::new(m)));
                                }
                            }
                            let p = check_privacy_in_use();
                            if p != last_privacy {
                                last_privacy = p;
                                let _ = ev_tx_h.send(WorkerEvent::PrivacyUpdated {
                                    mic: p.0,
                                    cam: p.1,
                                });
                            }
                            if let Some(raw_notifs) =
                                read_windows_notifications_if_changed(25, &mut wpn_stamp)
                            {
                                let d = dismissed_h.lock();
                                let vis: Vec<_> = raw_notifs
                                    .into_iter()
                                    .filter(|n| d.is_visible(n.id))
                                    .collect();
                                let _ = ev_tx_h.send(WorkerEvent::NotificationsUpdated(vis));
                            }
                            spawn_recycle_query(
                                recycle_in_flight_h.clone(),
                                shared_rec_h.clone(),
                                ev_tx_h.clone(),
                                notify_h.clone(),
                            );
                            notify_h();
                        }

                        // Staggered Stage 3 (+1050ms): Slow AI Quota disk scan & non-blocking Proxy probe
                        if stage2_done
                            && !stage3_done
                            && hub_boot.elapsed() >= Duration::from_millis(1050)
                        {
                            stage3_done = true;
                            let mut any_s3 = false;
                            if cfg.ai_quota.enabled {
                                if let Some(ai) = ai_collector.collect_if_due(&cfg.ai_quota, true) {
                                    let _ = ev_tx_h.send(WorkerEvent::AiQuotaUpdated(Box::new(ai)));
                                    any_s3 = true;
                                }
                            }
                            // Bluetooth/XInput battery enumeration can stall behind a device
                            // stack, so run it off the event hub.
                            last_periph_at = Instant::now();
                            spawn_peripheral_query(
                                peripherals_in_flight_h.clone(),
                                ev_tx_h.clone(),
                                notify_h_bg.clone(),
                            );
                            if cfg.stage_wall.show_proxy_in_menu_bar
                                && !proxy_in_flight.swap(true, Ordering::AcqRel)
                            {
                                last_proxy_at = Instant::now();
                                let ctrl_url = cfg.stage_wall.proxy_controller_url.clone();
                                let secret = cfg.stage_wall.proxy_secret.clone();
                                let ev_p = ev_tx_h.clone();
                                let notify_p = notify_h_bg.clone();
                                let in_flight = proxy_in_flight.clone();
                                let last_p = last_proxy.clone();
                                let streak = proxy_fail_streak.clone();
                                std::thread::spawn(move || {
                                    let p = probe_proxy_status(&ctrl_url, &secret);
                                    if p.active {
                                        streak.store(0, Ordering::Relaxed);
                                    } else {
                                        let cur = streak.load(Ordering::Relaxed);
                                        streak.store((cur + 1).min(4), Ordering::Relaxed);
                                    }
                                    *last_p.lock() = Some(p.clone());
                                    let _ = ev_p.send(WorkerEvent::ProxyUpdated(Box::new(p)));
                                    in_flight.store(false, Ordering::Release);
                                    notify_p();
                                });
                            }
                            if any_s3 {
                                notify_h();
                            }
                        }

                        // 1. Debounced desktop window scan with a bounded fallback.
                        if win_dirty && win_dirty_since.elapsed() >= Duration::from_millis(65) {
                            win_dirty = false;
                            last_window_scan_at = Instant::now();
                            let own = hwnds_h.lock().clone();
                            let dpi_s = (*dpi_h.lock()).max(0.5);
                            let icon_px = if dpi_s >= 1.75 { 144 } else { 112 };
                            let top_bar_h = if should_reserve_menubar_work_area(&cfg.menubar) {
                                (32.0 * dpi_s).round() as i32
                            } else {
                                0
                            };
                            let dock_zone_h = ((cfg.dock.icon_size + cfg.dock.bottom_offset + 24.0)
                                * dpi_s)
                                .round() as i32;
                            let started = Instant::now();
                            let scan = scan_desktop_windows(&own, top_bar_h, dock_zone_h);
                            SCANS.fetch_add(1, Ordering::Relaxed);
                            SCAN_US.fetch_add(started.elapsed().as_micros() as u64, Ordering::Relaxed);

                            preview_cache_h.lock().prune_closed();
                            // Prune stale per-HWND keys & retry entries so long sessions stay bounded
                            if icon_fail_retries.len() > 256 {
                                icon_fail_retries
                                    .retain(|_, (_, t)| t.elapsed() < Duration::from_secs(300));
                            }
                            let live_hwnd_keys: HashSet<String> = scan
                                .windows
                                .iter()
                                .map(|w| format!("hwnd:{}", w.hwnd))
                                .collect();
                            {
                                let mut seen = seen_h.lock();
                                if seen.len() > 384 {
                                    seen.retain(|k| {
                                        !k.starts_with("hwnd:") || live_hwnd_keys.contains(k)
                                    });
                                }
                            }

                            // Lazily extract icons ONLY for newly-seen running windows
                            let mut new_icon_sent = false;
                            for w in &scan.windows {
                                let is_uwp = w
                                    .exe_path
                                    .to_ascii_lowercase()
                                    .ends_with("applicationframehost.exe");
                                // Give each UWP app (Settings, Calculator, Photos, Store) its own
                                // per-HWND icon key so they NEVER overwrite each other!
                                let key = if is_uwp || w.exe_path.is_empty() {
                                    format!("hwnd:{}", w.hwnd)
                                } else {
                                    w.exe_path.clone()
                                };
                                let can_try = {
                                    let seen = seen_h.lock();
                                    if seen.contains(&key) {
                                        false
                                    } else if let Some(&(tries, last_at)) =
                                        icon_fail_retries.get(&key)
                                    {
                                        tries < 2 && last_at.elapsed() >= Duration::from_secs(15)
                                    } else {
                                        true
                                    }
                                };
                                if can_try {
                                    seen_h.lock().insert(key.clone());
                                    let bmp_opt = if is_uwp || w.exe_path.is_empty() {
                                        extract_window_icon_bgra(w.hwnd, icon_px as u32)
                                            .or_else(|| extract_icon_bgra(&w.exe_path, icon_px))
                                    } else {
                                        extract_icon_bgra(&w.exe_path, icon_px)
                                            .or_else(|| {
                                                extract_window_icon_bgra(w.hwnd, icon_px as u32)
                                            })
                                    };
                                    if let Some(bmp) = bmp_opt {
                                        icon_fail_retries.remove(&key);
                                        let _ = ev_tx_h
                                            .send(WorkerEvent::IconReady(key, Arc::new(bmp)));
                                        new_icon_sent = true;
                                    } else {
                                        let entry = icon_fail_retries
                                            .entry(key.clone())
                                            .or_insert((0, Instant::now()));
                                        entry.0 = entry.0.saturating_add(1);
                                        entry.1 = Instant::now();
                                        if entry.0 < 2 {
                                            seen_h.lock().remove(&key);
                                        }
                                    }
                                }
                            }

                            let saw_cloaked = scan.saw_cloaked;
                            let sig = compute_window_scan_sig(&scan);
                            unchanged_scans = if sig == last_win_sig && !saw_cloaked {
                                unchanged_scans.saturating_add(1)
                            } else {
                                0
                            };
                            if sig != last_win_sig {
                                last_win_sig = sig;
                                SCAN_CHANGES.fetch_add(1, Ordering::Relaxed);
                                let _ = ev_tx_h.send(WorkerEvent::WindowsUpdated(Box::new(scan)));
                                notify_h();
                            } else if new_icon_sent {
                                notify_h();
                            }
                            if cloak_rescan.note(saw_cloaked, Instant::now()) {
                                win_dirty = true;
                                win_dirty_since = Instant::now();
                            }
                        }

                        // 2. Debounced event-driven WPN notification read (0 idle SSD write!)
                        if notif_dirty && notif_dirty_since.elapsed() >= Duration::from_millis(280)
                        {
                            notif_dirty = false;
                            if let Some(raw) =
                                read_windows_notifications_if_changed(25, &mut wpn_stamp)
                            {
                                let d = dismissed_h.lock();
                                let vis: Vec<_> = raw
                                    .into_iter()
                                    .filter(|n| d.is_visible(n.id))
                                    .collect();
                                let _ = ev_tx_h.send(WorkerEvent::NotificationsUpdated(vis));
                                notify_h();
                            }
                        }

                        // 3. Lightweight system stats (CPU / RAM / Battery / Net, ~20us, 0 disk I/O!)
                        if need_live_stats
                            && last_stats_at.elapsed() >= Duration::from_millis(stats_interval_ms)
                        {
                            last_stats_at = Instant::now();
                            // Slowly refresh recycle bin count once per 60s (instead of 1.2s!)
                            if !is_fullscreen && last_recycle_at.elapsed() >= Duration::from_secs(60)
                            {
                                last_recycle_at = Instant::now();
                                spawn_recycle_query(
                                    recycle_in_flight_h.clone(),
                                    shared_rec_h.clone(),
                                    ev_tx_h.clone(),
                                    notify_h_bg.clone(),
                                );
                            }
                            let next = stats_sampler.sample_with_recycle(
                                shared_bri_h.load(Ordering::Relaxed),
                                shared_rec_h.load(Ordering::Relaxed),
                            );
                            if stats_visibly_changed(&last_stats, &next) {
                                last_stats = next.clone();
                                let _ = ev_tx_h.send(WorkerEvent::StatsUpdated(next));
                                notify_h();
                            }
                        }

                        // 4. AI Quota (strictly obeys cfg.ai_quota.refresh_sec + file mtime/len cache!)
                        if stage3_done && !is_fullscreen && cfg.ai_quota.enabled {
                            if let Some(ai) = ai_collector.collect_if_due(&cfg.ai_quota, false) {
                                let _ = ev_tx_h.send(WorkerEvent::AiQuotaUpdated(Box::new(ai)));
                                notify_h();
                            }
                            let relay_interval =
                                Duration::from_secs(cfg.ai_quota.refresh_sec.max(90) as u64);
                            let relays_due =
                                last_relay_at.is_none_or(|t| t.elapsed() >= relay_interval);
                            if relays_due {
                                let enabled_relays: Vec<_> = cfg
                                    .ai_quota
                                    .relays
                                    .iter()
                                    .filter(|r| r.enabled)
                                    .cloned()
                                    .collect();
                                if !enabled_relays.is_empty() {
                                    last_relay_at = Some(Instant::now());
                                    let ev_r = ev_tx_h.clone();
                                    let notify_r = notify_h_bg.clone();
                                    let show_used = cfg.ai_quota.show_used_pct;
                                    let low_thr = cfg.ai_quota.low_threshold;
                                    std::thread::spawn(move || {
                                        let results: Vec<AiProviderQuota> = enabled_relays
                                            .iter()
                                            .map(|r| query_relay_quota(r, show_used, low_thr))
                                            .collect();
                                        let _ = ev_r.send(WorkerEvent::RelaysUpdated(results));
                                        notify_r();
                                    });
                                }
                            }
                        }

                        // 5. Non-blocking Proxy status with exponential backoff when no Clash is running!
                        let proxy_backoff_secs = match proxy_fail_streak.load(Ordering::Relaxed) {
                            0 => 20,
                            1 => 40,
                            2 => 80,
                            _ => 120,
                        };
                        if stage3_done
                            && !is_fullscreen
                            && cfg.stage_wall.show_proxy_in_menu_bar
                            && last_proxy_at.elapsed() >= Duration::from_secs(proxy_backoff_secs)
                            && !proxy_in_flight.swap(true, Ordering::AcqRel)
                        {
                            last_proxy_at = Instant::now();
                            let ctrl_url = cfg.stage_wall.proxy_controller_url.clone();
                            let secret = cfg.stage_wall.proxy_secret.clone();
                            let ev_p = ev_tx_h.clone();
                            let notify_p = notify_h_bg.clone();
                            let in_flight = proxy_in_flight.clone();
                            let last_p = last_proxy.clone();
                            let streak = proxy_fail_streak.clone();
                            std::thread::spawn(move || {
                                let p = probe_proxy_status(&ctrl_url, &secret);
                                if p.active {
                                    streak.store(0, Ordering::Relaxed);
                                } else {
                                    let cur = streak.load(Ordering::Relaxed);
                                    streak.store((cur + 1).min(4), Ordering::Relaxed);
                                }
                                let changed = {
                                    let mut guard = last_p.lock();
                                    let diff = guard.as_ref().is_none_or(|prev| {
                                        prev.active != p.active
                                            || prev.delay_ms != p.delay_ms
                                            || prev.mode != p.mode
                                            || prev.node_name != p.node_name
                                    });
                                    if diff {
                                        *guard = Some(p.clone());
                                    }
                                    diff
                                };
                                if changed {
                                    let _ = ev_p.send(WorkerEvent::ProxyUpdated(Box::new(p)));
                                    notify_p();
                                }
                                in_flight.store(false, Ordering::Release);
                            });
                        }

                        // 6. Live Weather for active Weather Desktop Widgets (lazy at Stage 3 + every 20 min!)
                        if stage3_done && !is_fullscreen && cfg.widgets.enabled {
                            let mut due_cities: Vec<(String, String)> = Vec::new();
                            let mut active_keys: HashSet<String> = HashSet::new();
                            for item in &cfg.widgets.items {
                                if item.kind == "weather" {
                                    let city = if item.title.trim().is_empty() {
                                        cfg.widgets.weather_city.clone()
                                    } else {
                                        item.title.clone()
                                    };
                                    let key = normalize_weather_city_key(&city);
                                    active_keys.insert(key.clone());
                                    let due = weather_fetched_at
                                        .get(&key)
                                        .is_none_or(|t| t.elapsed() >= Duration::from_secs(20 * 60));
                                    if due && !due_cities.iter().any(|(k, _)| k == &key) {
                                        weather_fetched_at.insert(key.clone(), Instant::now());
                                        due_cities.push((key, city));
                                    }
                                }
                            }
                            if weather_fetched_at.len() > 32 {
                                weather_fetched_at.retain(|k, _| active_keys.contains(k));
                            }
                            if !due_cities.is_empty() {
                                let ev_tx_w = ev_tx_h.clone();
                                let notify_w = notify_h_bg.clone();
                                std::thread::spawn(move || {
                                    for (key, city) in due_cities {
                                        let weather = fetch_weather_for_city(&city);
                                        let _ = ev_tx_w.send(WorkerEvent::WeatherUpdated {
                                            key,
                                            weather: Box::new(weather),
                                        });
                                        notify_w();
                                    }
                                });
                            }
                        }

                        // 7. Gentle 30s peripheral battery sync (Bluetooth PnP cache + XInput; ~1.5ms, 0 disk I/O)
                        if stage3_done
                            && !is_fullscreen
                            && last_periph_at.elapsed() >= Duration::from_secs(30)
                        {
                            last_periph_at = Instant::now();
                            spawn_peripheral_query(
                                peripherals_in_flight_h.clone(),
                                ev_tx_h.clone(),
                                notify_h_bg.clone(),
                            );
                        }
                    }

                    // Ordered teardown: revoke WinRT SMTC & stop SetWinEventHook BEFORE closing handles!
                    drop(media_watcher);
                    stop_desktop_window_event_hook();
                    if let Some(wh) = win_hook_handle {
                        let _ = wh.join();
                    }
                    unsafe {
                        let _ = CloseHandle(HANDLE(win_wake_raw as *mut _));
                        let _ = CloseHandle(HANDLE(media_wake_raw as *mut _));
                    }
                })
            {
                threads.push(h);
            }
        }

        Self {
            cmd_tx,
            event_rx,
            stop,
            stop_event_raw,
            hub_wake_raw,
            wake_pending,
            session_locked,
            fullscreen_active,
            window_previews,
            preview_jobs,
            own_hwnds,
            shared_dpi,
            threads,
        }
    }

    pub fn retain_stage_requests(&self, wanted: impl Fn(isize, u32) -> bool) {
        self.preview_jobs.lock().stage_pending.retain(|(hwnd, r)| wanted(*hwnd, r.pid) && Arc::strong_count(r) > 1);
    }

    pub fn current_preview(&self, hwnd: isize, bmp: &Arc<IconBitmap>) -> bool {
        self.window_previews.lock().get(hwnd).is_some_and(|latest| Arc::ptr_eq(&latest, bmp))
    }

    /// Clears the coalesced UI wakeup flag right BEFORE draining `event_rx` on the UI thread.
    #[inline]
    pub fn ack_ui_wake(&self) {
        self.wake_pending.store(false, Ordering::Release);
    }

    pub fn set_session_locked(&self, locked: bool) {
        let prev = self.session_locked.swap(locked, Ordering::SeqCst);
        if locked {
            self.window_previews.lock().clear();
        }
        if prev && !locked && self.hub_wake_raw != 0 {
            unsafe {
                let _ = SetEvent(HANDLE(self.hub_wake_raw as *mut _));
            }
        }
    }

    pub fn set_fullscreen_active(&self, active: bool) {
        let prev = self.fullscreen_active.swap(active, Ordering::SeqCst);
        if prev && !active && self.hub_wake_raw != 0 {
            unsafe {
                let _ = SetEvent(HANDLE(self.hub_wake_raw as *mut _));
            }
        }
    }

    pub fn register_own_hwnd(&self, hwnd: isize) {
        self.own_hwnds.lock().insert(hwnd);
    }

    pub fn unregister_own_hwnd(&self, hwnd: isize) {
        self.own_hwnds.lock().remove(&hwnd);
    }

    pub fn set_dpi_scale(&self, dpi: f32) {
        *self.shared_dpi.lock() = dpi.max(0.5);
    }

    pub fn send(&self, cmd: WorkerCommand) {
        let _ = self.cmd_tx.send(cmd);
    }
}

impl Drop for BackgroundRuntime {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::SeqCst);
        let _ = self.cmd_tx.send(WorkerCommand::Shutdown);
        stop_desktop_window_event_hook();
        if self.stop_event_raw != 0 {
            unsafe {
                let _ = SetEvent(HANDLE(self.stop_event_raw as *mut _));
            }
        }
        // Join all worker threads BEFORE closing shared kernel handles (prevents UAF / handle reuse UB!)
        for h in self.threads.drain(..) {
            // RegisterDragDrop makes the UI thread an OLE STA. Keep COM calls and
            // sent window messages flowing while the event hub releases WinRT.
            // Still join before closing shared handles, including on non-STA hosts.
            use std::os::windows::io::AsRawHandle;
            use windows::Win32::System::Com::{CoWaitForMultipleHandles, COWAIT_DEFAULT};
            if !h.is_finished() {
                unsafe {
                    let _ = CoWaitForMultipleHandles(
                        COWAIT_DEFAULT.0 as u32, u32::MAX, &[HANDLE(h.as_raw_handle())],
                    );
                }
            }
            let _ = h.join();
        }
        if self.stop_event_raw != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.stop_event_raw as *mut _));
            }
            self.stop_event_raw = 0;
        }
        if self.hub_wake_raw != 0 {
            unsafe {
                let _ = CloseHandle(HANDLE(self.hub_wake_raw as *mut _));
            }
            self.hub_wake_raw = 0;
        }
    }
}

fn needs_live_stats(cfg: &MacDeskConfig, locked: bool) -> bool {
    !locked
        && ((cfg.menubar.enabled && (cfg.menubar.show_stats || cfg.menubar.show_net_speed))
            || (cfg.menubar.secondary.enabled
                && (cfg.menubar.secondary.show_stats || cfg.menubar.secondary.show_net_speed))
            || cfg.widgets.enabled
            || (cfg.dock.enabled && cfg.dock.meters.shown_on(false))
            || (cfg.dock.secondary_enabled && cfg.dock.meters.shown_on(true)))
}

fn foreground_probe_interval_ms(cfg: &MacDeskConfig, locked: bool, suspended: bool) -> Option<u64> {
    if locked {
        return None;
    }
    if suspended {
        return Some(500);
    }
    (cfg.menubar.enabled
        || cfg.menubar.secondary.enabled
        || cfg.dock.enabled
        || cfg.dock.secondary_enabled
        || cfg.island.enabled
        || cfg.widgets.enabled
        || cfg.keys.global_enabled
        || cfg.compatibility.enabled)
        .then_some(1000)
}

/// DWM may uncloak a restored window without another shell event. Limit
/// retries for permanently cloaked windows, then rearm on the next scan.
#[derive(Default)]
struct CloakRescan {
    used: u8,
    resting_until: Option<Instant>,
}

impl CloakRescan {
    const BURST: u8 = 6;
    const COOLDOWN: Duration = Duration::from_secs(2);

    /// Records the outcome of one scan and tells whether another one is due.
    fn note(&mut self, saw_cloaked: bool, now: Instant) -> bool {
        if !saw_cloaked {
            self.used = 0;
            self.resting_until = None;
            return false;
        }
        if self.resting_until.is_some_and(|until| now < until) {
            return false;
        }
        self.resting_until = None;
        if self.used >= Self::BURST {
            self.used = 0;
            self.resting_until = Some(now + Self::COOLDOWN);
            return false;
        }
        self.used += 1;
        true
    }
}

fn stats_visibly_changed(a: &SystemStats, b: &SystemStats) -> bool {
    a.cpu_pct != b.cpu_pct
        || a.ram_pct != b.ram_pct
        || a.battery_pct != b.battery_pct
        || a.battery_charging != b.battery_charging
        || a.has_battery != b.has_battery
        || a.brightness != b.brightness
        || a.recycle_count != b.recycle_count
        || format_net_speed_short(a.net_rx_bps) != format_net_speed_short(b.net_rx_bps)
        || (a.process_mem_mb - b.process_mem_mb).abs() >= 0.5
}

fn compute_window_scan_sig(scan: &WindowScanResult) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    scan.active_hwnd.hash(&mut h);
    scan.active_exe_path.hash(&mut h);
    scan.active_class.hash(&mut h);
    scan.active_app_name.hash(&mut h);
    scan.active_window_title.hash(&mut h);
    scan.fullscreen_active.hash(&mut h);
    scan.primary_has_maximized.hash(&mut h);
    scan.foreground_overlaps_menubar.hash(&mut h);
    scan.dock_overlapped.hash(&mut h);
    scan.windows.len().hash(&mut h);
    for w in &scan.windows {
        w.hwnd.hash(&mut h);
        w.title.hash(&mut h);
        w.app_name.hash(&mut h);
        w.exe_path.hash(&mut h);
        w.relaunch_exe.hash(&mut h);
        w.app_user_model_id.hash(&mut h);
        w.minimized.hash(&mut h);
        w.maximized.hash(&mut h);
        // Window geometry matters to the per-monitor Stage Wall hand-off and to preview
        // aspect ratios. Hash it for every normal window, not only maximized ones.
        w.rect.map(|r| (r.left, r.top, r.right, r.bottom)).hash(&mut h);
        w.is_active.hash(&mut h);
    }
    h.finish()
}

fn wallpaper_backdrop_sig(path: &str, w: i32, h: i32, blur_pct: u8) -> (String, u64, u64, i32, i32, u8) {
    let target = if !path.is_empty() && std::path::Path::new(path).exists() {
        PathBuf::from(path)
    } else {
        std::env::var_os("APPDATA")
            .map(|d| PathBuf::from(d).join("Microsoft").join("Windows").join("Themes").join("TranscodedWallpaper"))
            .unwrap_or_else(|| PathBuf::from(path))
    };
    let (mtime_ns, len) = std::fs::metadata(&target)
        .ok()
        .map(|m| {
            let ns = m
                .modified()
                .ok()
                .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
                .map(|d| d.as_nanos() as u64)
                .unwrap_or(0);
            (ns, m.len())
        })
        .unwrap_or((0, 0));
    (path.to_ascii_lowercase(), mtime_ns, len, w, h, blur_pct)
}

#[cfg(test)]
mod profile_tests {
    use super::*;
    use std::fs;
    use std::os::windows::fs::OpenOptionsExt;

    #[test]
    fn shutdown_keeps_notification_order_and_latest_config_per_profile() {
        use WorkerCommand::*;
        let save = |profile: &str, theme: &str| SaveConfigDisk {
            dir: profile.into(),
            cfg: Box::new(MacDeskConfig { theme: theme.into(), ..Default::default() }),
        };
        let batch = command_batch([
            save("a", "dark"), DismissNotif(42), SetBrightness(80), LoadCatalog,
            ClearAllNotifs(50), save("b", "dark"), save("a", "light"),
            Shutdown, save("a", "auto"),
        ]);
        assert!(matches!(batch.as_slice(), [DismissNotif(42), ClearAllNotifs(50),
            SaveConfigDisk { .. }, SaveConfigDisk { .. }, Shutdown]));
        for (profile, theme) in [("a", "light"), ("b", "dark")] {
            assert!(batch.iter().any(|cmd| matches!(cmd, SaveConfigDisk { dir, cfg }
                if dir == Path::new(profile) && cfg.theme == theme)));
        }
    }

    #[test]
    fn peripheral_query_rearms_after_each_snapshot() {
        let busy = Arc::new(AtomicBool::new(false));
        let (tx, rx) = crossbeam_channel::unbounded();
        let (done, wake) = crossbeam_channel::unbounded();
        for _ in 0..2 {
            let done = done.clone();
            spawn_peripheral_query(busy.clone(), tx.clone(), move || { let _ = done.send(()); });
            wake.recv_timeout(Duration::from_secs(15)).unwrap();
            assert!(!busy.load(Ordering::Acquire));
            assert!(matches!(rx.try_recv(), Ok(WorkerEvent::PeripheralsUpdated(..))));
        }
    }

    #[test]
    fn normal_batch_coalesces_controls_without_dropping_actions() {
        use WorkerCommand::*;
        let batch = command_batch([SetVolume(1), RefreshOsEnv, SetVolume(3),
            RefreshOsEnv, SetBrightness(2), LoadLogs]);
        assert!(matches!(batch.as_slice(), [LoadLogs, RefreshOsEnv, SetVolume(3), SetBrightness(2)]));
    }

    #[test]
    fn downloads_and_dismissals_follow_the_active_profile() {
        let root = std::env::temp_dir().join(format!("macdesk-profile-{}", std::process::id()));
        let first = WorkerPaths::new(&ConfigStore::load_from(root.join("first")).unwrap());
        let second = WorkerPaths::new(&ConfigStore::load_from(root.join("second")).unwrap());
        assert_eq!(first.updates, root.join("first").join("updates"));
        assert_eq!(first.dismissed, root.join("first").join("dismissed-notifs.json"));
        assert_ne!(first.updates, second.updates);

        let mut dismissed = DismissedNotifs::default();
        dismissed.dismissed_ids.insert(42);
        dismissed.save(&first.dismissed).unwrap();
        assert!(!DismissedNotifs::load(&first.dismissed).is_visible(42));
        assert!(DismissedNotifs::load(&second.dismissed).is_visible(42));

        // A failed replacement must preserve the last good copy.
        let lock = fs::OpenOptions::new().read(true).share_mode(0)
            .open(&first.dismissed).unwrap();
        dismissed.dismissed_ids.clear();
        assert!(dismissed.save(&first.dismissed).is_err());
        drop(lock);
        assert!(fs::read_dir(first.dismissed.parent().unwrap()).unwrap().all(|entry| {
            !entry.unwrap().file_name().to_string_lossy().ends_with(".tmp")
        }));
        assert!(!DismissedNotifs::load(&first.dismissed).is_visible(42));
        dismissed.save(&first.dismissed).unwrap();
        assert!(DismissedNotifs::load(&first.dismissed).is_visible(42));
        fs::remove_dir_all(root).unwrap();
    }
}

#[cfg(test)]
mod cloak_rescan_tests {
    use super::*;

    #[test]
    fn a_clean_scan_asks_for_nothing_and_resets_the_budget() {
        let mut r = CloakRescan::default();
        let t = Instant::now();
        for _ in 0..3 {
            assert!(r.note(true, t));
        }
        assert!(!r.note(false, t));
        // The budget is whole again: the full burst is available.
        for i in 0..CloakRescan::BURST {
            assert!(r.note(true, t), "step {i} should be granted");
        }
    }

    #[test]
    fn a_window_that_stays_cloaked_cannot_switch_the_rescan_off_for_good() {
        let mut r = CloakRescan::default();
        let t = Instant::now();
        for i in 0..CloakRescan::BURST {
            assert!(r.note(true, t), "step {i} of the burst should be granted");
        }
        assert!(!r.note(true, t), "burst is spent");
        assert!(!r.note(true, t + CloakRescan::COOLDOWN / 2), "still resting");
        // Past the cooldown the burst starts again, so a later window is picked up.
        assert!(r.note(true, t + CloakRescan::COOLDOWN), "budget must come back");
    }

    #[test]
    fn a_clean_scan_during_the_rest_rearms_immediately() {
        let mut r = CloakRescan::default();
        let t = Instant::now();
        for _ in 0..=CloakRescan::BURST {
            r.note(true, t);
        }
        assert!(!r.note(false, t + Duration::from_millis(10)));
        assert!(r.note(true, t + Duration::from_millis(20)));
    }
}

#[cfg(test)]
mod window_preview_tests {
    use super::*;

    #[test]
    fn preview_backoff_is_bounded_and_resets_on_change() {
        assert_eq!(preview_interval(2, 0), Duration::from_millis(350));
        assert_eq!(preview_interval(3, 0), Duration::from_millis(1050));
        assert_eq!(preview_interval(5, 0), Duration::from_millis(1050));
        assert_eq!(preview_interval(6, 0), Duration::from_millis(2100));
        assert_eq!(preview_interval(u8::MAX, 0), preview_interval(6, 0));
        assert_eq!(preview_interval(6, 4999), Duration::from_millis(2100));
        assert_eq!(preview_interval(0, 0), PREVIEW_ROLL_INTERVAL);
        assert_eq!(preview_interval(0, 4999), PREVIEW_ROLL_INTERVAL);
        assert_eq!(preview_interval(0, 5000), Duration::from_secs(3));
        assert_eq!(preview_interval(255, 60_000), Duration::from_secs(3));
    }

    #[test]
    fn preview_fallback_slots_are_bounded_and_reusable() {
        let jobs = Arc::new(Mutex::new(PreviewJobs::default()));
        let mut slots: Vec<_> = (1..=4).map(|id| PreviewSlot::reserve(&jobs, id).unwrap()).collect();
        for hwnd in [5, 5, 1] {
            assert!(PreviewSlot::reserve(&jobs, hwnd).is_none());
        }
        assert_eq!(jobs.lock().pending.len(), 1);
        assert!(slots[0].advance());
        assert_eq!(slots[0].hwnd, 5);
        assert_eq!(jobs.lock().active.len(), 4);
        assert!(!slots[0].advance());
        let next = PreviewSlot::reserve(&jobs, 5).unwrap();
        drop(slots);
        assert!(jobs.lock().active.contains(&5));
        drop(next);
        assert!(jobs.lock().active.is_empty());
    }

    #[test]
    fn stage_requests_share_slots_but_do_not_evict_dock_requests() {
        let jobs = Arc::new(Mutex::new(PreviewJobs::default()));
        let mut slots: Vec<_> = (1..=5).filter_map(|id| PreviewSlot::reserve(&jobs, id)).collect();
        for id in 6..=21 {
            assert!(PreviewSlot::reserve_for(&jobs, id, Some(Arc::new(StageCapture { pid: 99, bounds: (960, 540) }))).is_none());
        }
        for id in 5..=21 {
            assert!(slots[0].advance());
            assert_eq!(slots[0].hwnd, id);
            assert_eq!(slots[0].stage.as_ref().map(|r| r.pid), (id > 5).then_some(99));
        }
        assert!(!slots[0].advance());
    }

    #[test]
    fn resized_stage_capture_waits_for_dock_and_replaces_stale_size() {
        let jobs = Arc::new(Mutex::new(PreviewJobs::default()));
        let mut slot = PreviewSlot::reserve(&jobs, 1).unwrap();
        for w in [640, 960, 1280] {
            let req = Arc::new(StageCapture { pid: 99, bounds: (w, 720) });
            assert!(PreviewSlot::reserve_for(&jobs, 1, Some(req)).is_none());
        }
        assert!(slot.advance());
        assert_eq!(slot.stage.as_ref().unwrap().bounds, (1280, 720));
        for _ in 0..2 { assert!(PreviewSlot::reserve(&jobs, 1).is_none()); }
        assert!(slot.advance());
        assert!(slot.stage.is_none());
        assert!(!slot.advance());
    }

    #[test]
    fn preview_backlog_keeps_only_five_recent_windows() {
        let jobs = Arc::new(Mutex::new(PreviewJobs::default()));
        let mut slots: Vec<_> = (1..=20).filter_map(|id| PreviewSlot::reserve(&jobs, id)).collect();
        assert_eq!(slots.len(), 4);
        for hwnd in 16..=20 {
            assert!(slots[0].advance());
            assert_eq!(slots[0].hwnd, hwnd);
        }
        assert!(!slots[0].advance());
    }

    fn solid_preview(byte: u8) -> IconBitmap {
        IconBitmap {
            width: 2,
            height: 2,
            pixels: vec![byte; 16],
        }
    }

    #[test]
    fn stable_scans_back_off_only_with_a_live_hook() {
        assert_eq!(scan_fallback(2, true), Duration::from_millis(800));
        assert_eq!(scan_fallback(3, true), Duration::from_millis(1600));
        assert_eq!(scan_fallback(u8::MAX, false), Duration::from_millis(800));
        assert_eq!(scan_fallback(0, true), Duration::from_millis(800));
    }

    /// A private desktop fixture supplies five painted HWNDs and controls their
    /// lifetime. This test never changes the state of a user's windows.
    #[test]
    #[ignore = "requires five isolated test windows"]
    fn minimized_last_frames_end_to_end() {
        use macdesk_gfx::device::{GpuDevice, RendererMode};
        use macdesk_win32::windows::is_window_minimized;
        let fixtures: Vec<(isize, u32)> = std::env::var("MACDESK_PREVIEW_FIXTURES").unwrap()
            .split(',').map(|pair| {
                let (h, color) = pair.split_once(':').unwrap();
                (h.parse().unwrap(), color.parse().unwrap())
            }).collect();
        assert_eq!(fixtures.len(), 5);
        let gpu = GpuDevice::new_with_mode(RendererMode::Warp).unwrap();
        let cache = Mutex::new(WindowPreviewCache::new());
        let mut cold = Vec::new();
        let mut hot = Vec::new();
        for round in 0..6 {
            cache.lock().clear();
            for &(h, expected) in &fixtures {
                let start = Instant::now();
                let frame = macdesk_win32::window_preview::capture_visible_window_print(h).unwrap();
                let center = ((frame.height / 2 * frame.width + frame.width / 2) * 4) as usize;
                assert_eq!(u32::from_le_bytes(frame.pixels[center..center+4].try_into().unwrap()), expected);
                assert!(cache_window_preview(&cache, h, frame));
                cold.push(start.elapsed().as_micros());
            }
            println!("ready {round}");
            let deadline = Instant::now() + Duration::from_secs(8);
            while !fixtures.iter().all(|&(h, _)| is_window_minimized(h)) {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            for _ in 0..5 {
                for &(h, expected) in fixtures.iter().rev() {
                    let start = Instant::now();
                    let pic = cache.lock().get(h).unwrap();
                    assert_eq!(u32::from_le_bytes(pic.pixels[..4].try_into().unwrap()), expected);
                    assert!(gpu.put_window_preview(h, pic.width, pic.height, &pic.pixels));
                    assert!(gpu.get_window_preview(h).is_some());
                    hot.push(start.elapsed().as_micros());
                    gpu.forget_window_preview(h);
                    assert!(gpu.get_window_preview(h).is_none());
                }
            }
            println!("sampled {round}");
            let deadline = Instant::now() + Duration::from_secs(8);
            while fixtures.iter().any(|&(h, _)| is_window_minimized(h)) {
                assert!(Instant::now() < deadline);
                std::thread::sleep(Duration::from_millis(5));
            }
            std::thread::sleep(Duration::from_millis(350));
        }
        cold.sort_unstable();
        hot.sort_unstable();
        println!("P95 capture {} us, minimized upload {} us", cold[28], hot[142]);
    }

    #[test]
    fn cached_preview_can_be_uploaded_on_demand_then_released() {
        use macdesk_gfx::device::{GpuDevice, RendererMode};
        let gpu = GpuDevice::new_with_mode(RendererMode::Warp).expect("WARP GPU");
        let cache = Mutex::new(WindowPreviewCache::new());
        assert!(cache_window_preview(&cache, 77, solid_preview(12)));
        assert!(gpu.get_window_preview(77).is_none());
        let frame = cache.lock().get(77).unwrap();
        assert!(gpu.put_window_preview(77, frame.width, frame.height, &frame.pixels));
        assert!(gpu.get_window_preview(77).is_some());
        gpu.clear_window_previews();
        assert!(gpu.get_window_preview(77).is_none());
        assert!(Arc::ptr_eq(&frame, &cache.lock().get(77).unwrap()));
    }

    #[test]
    fn five_window_uploads_keep_identity_across_fifty_release_cycles() {
        use macdesk_gfx::device::{GpuDevice, RendererMode};
        let gpu = GpuDevice::new_with_mode(RendererMode::Warp).unwrap();
        let mut cache = WindowPreviewCache::new();
        let mut cold = Vec::new();
        let mut hot = Vec::new();
        for _ in 0..50 {
            cache.clear();
            for hwnd in 1..=5isize {
                let mut frame = solid_preview(hwnd as u8);
                frame.width = 480;
                frame.height = 270;
                frame.pixels = vec![hwnd as u8;480*270*4];
                let now = Instant::now();
                assert!(cache.insert_if_changed(hwnd,frame));
                let stored = cache.get(hwnd).unwrap();
                assert!(gpu.put_window_preview(hwnd,stored.width,stored.height,&stored.pixels));
                cold.push(now.elapsed().as_micros());
            }
            for hwnd in (1..=5isize).rev() {
                let now = Instant::now();
                assert_eq!(cache.get(hwnd).unwrap().pixels[0],hwnd as u8);
                assert!(gpu.get_window_preview(hwnd).is_some());
                hot.push(now.elapsed().as_nanos());
            }
            gpu.clear_window_previews();
            assert!((1..=5).all(|id|gpu.get_window_preview(id).is_none()));
        }
        cold.sort_unstable();
        hot.sort_unstable();
        println!("Synthetic upload P95 {} us, cache lookup P95 {} ns",cold[237],hot[237]);
    }

    #[test]
    fn rolling_cache_serves_latest_frame_on_demand() {
        let cache = Mutex::new(WindowPreviewCache::new());
        assert!(cache_window_preview(&cache, 77, solid_preview(10)));
        let first = cache.lock().get(77).unwrap();
        assert!(!cache_window_preview(&cache, 77, solid_preview(10)));
        assert!(Arc::ptr_eq(&first, &cache.lock().get(77).unwrap()));
        assert!(cache_window_preview(&cache, 77, solid_preview(11)));
        assert_eq!(cache.lock().get(77).unwrap().pixels, solid_preview(11).pixels);

        let mut changed = solid_preview(11);
        *changed.pixels.last_mut().unwrap() = 2;
        assert!(cache_window_preview(&cache, 77, changed.clone()));
        changed.pixels[0] = 3;
        assert!(cache_window_preview(&cache, 77, changed.clone()));
        changed.width = 1;
        changed.height = 4;
        assert!(cache_window_preview(&cache, 77, changed));
    }

    #[test]
    fn reset_invalidates_inflight_frames_even_if_reenabled() {
        let mut cache = WindowPreviewCache::new();
        cache.insert(17, Arc::new(solid_preview(10)));
        let generation = cache.generation;
        cache.clear();
        assert_ne!(generation, cache.generation);
        assert!(cache.get(17).is_none());
        assert!(cache.order.is_empty());
    }

    #[test]
    fn recycled_hwnd_drops_previous_process_pixels_and_order() {
        let mut cache = WindowPreviewCache::new();
        cache.insert(0, Arc::new(solid_preview(42)));
        cache.entries.get_mut(&0).unwrap().0 = 1;
        assert!(cache.get(0).is_none());
        assert!(cache.order.is_empty());
        cache.insert(0, Arc::new(solid_preview(42)));
        cache.prune_closed();
        assert!(cache.entries.is_empty() && cache.order.is_empty());
    }

    #[test]
    fn identical_frames_refresh_recency_without_replacing_pixels() {
        let mut cache = WindowPreviewCache::new();
        for i in 1..=WindowPreviewCache::MAX_ENTRIES as isize {
            assert!(cache.insert_if_changed(i, solid_preview(7)));
        }
        assert!(!cache.insert_if_changed(1, solid_preview(7)));
        assert!(cache.insert_if_changed(99, solid_preview(7)));
        assert!(cache.get(1).is_some());
        assert!(cache.get(2).is_none());
        assert_eq!(cache.entries.len(), WindowPreviewCache::MAX_ENTRIES);
    }
}

#[cfg(test)]
mod foreground_probe_tests {
    use super::*;
    #[test]
    fn secondary_only_shell_tracks_windows_and_samples_enabled_meters() {
        let mut cfg = MacDeskConfig::default();
        cfg.menubar.enabled = false;
        cfg.dock.enabled = false;
        cfg.island.enabled = false;
        cfg.widgets.enabled = false;
        cfg.keys.global_enabled = false;
        cfg.compatibility.enabled = false;
        assert!(!needs_live_stats(&cfg, false));
        assert_eq!(foreground_probe_interval_ms(&cfg, false, false), None);

        cfg.menubar.secondary.enabled = true;
        cfg.menubar.secondary.show_stats = true;
        assert!(needs_live_stats(&cfg, false));
        assert!(!needs_live_stats(&cfg, true));
        assert_eq!(foreground_probe_interval_ms(&cfg, false, false), Some(1000));

        cfg.menubar.secondary.enabled = false;
        cfg.dock.secondary_enabled = true;
        cfg.dock.meters.cpu = true;
        cfg.dock.meters.displays = macdesk_core::config::DockMeterDisplays::Secondary;
        assert!(needs_live_stats(&cfg, false));
        assert_eq!(foreground_probe_interval_ms(&cfg, false, false), Some(1000));
    }

    #[test]
    fn fullscreen_exit_is_observed_with_all_statistics_and_widgets_disabled() {
        let mut cfg = MacDeskConfig::default();
        cfg.menubar.show_stats = false;
        cfg.menubar.show_net_speed = false;
        cfg.widgets.enabled = false;
        assert_eq!(foreground_probe_interval_ms(&cfg, false, false), Some(1000));
        cfg.menubar.enabled = false;
        cfg.dock.enabled = false;
        cfg.island.enabled = false;
        cfg.keys.global_enabled = false;
        cfg.compatibility.enabled = false;
        assert_eq!(foreground_probe_interval_ms(&cfg, false, true), Some(500));
        assert_eq!(foreground_probe_interval_ms(&cfg, true, true), None);
        assert_eq!(foreground_probe_interval_ms(&cfg, false, false), None);
    }

    #[test]
    fn dock_live_frame_interval_follows_config_and_clamps() {
        assert_eq!(dock_live_frame_interval(10).as_millis(), 100);
        assert_eq!(dock_live_frame_interval(20).as_millis(), 50);
        assert_eq!(dock_live_frame_interval(5).as_millis(), 200);
        assert_eq!(dock_live_frame_interval(0).as_millis(), 500);
        assert_eq!(dock_live_frame_interval(99).as_millis(), 33);
    }
}
