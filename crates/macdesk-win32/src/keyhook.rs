use crossbeam_channel::{unbounded, Sender};
use macdesk_core::config::{parse_hotkey_combo, KeysConfig, ParsedHotkey};
use parking_lot::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicIsize, AtomicU32, Ordering};
use std::sync::OnceLock;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows::Win32::System::Threading::{
    GetCurrentThread, GetCurrentThreadId, SetThreadPriority, THREAD_PRIORITY_ABOVE_NORMAL,
};
use windows::Win32::UI::Input::KeyboardAndMouse::{
    GetAsyncKeyState, SendInput, INPUT, INPUT_0, INPUT_KEYBOARD, KEYBDINPUT, KEYBD_EVENT_FLAGS,
    KEYEVENTF_KEYUP, VIRTUAL_KEY, VK_CONTROL, VK_DOWN, VK_LEFT, VK_LWIN, VK_MENU, VK_RETURN,
    VK_RIGHT, VK_RWIN, VK_SHIFT, VK_UP, VK_VOLUME_DOWN, VK_VOLUME_MUTE, VK_VOLUME_UP,
};
use windows::Win32::UI::WindowsAndMessaging::{
    CallNextHookEx, DispatchMessageW, GetMessageW, PostMessageW, PostThreadMessageW,
    SetWindowsHookExW, TranslateMessage, UnhookWindowsHookEx,
    KBDLLHOOKSTRUCT, MSG, WH_KEYBOARD_LL,
    WM_KEYDOWN, WM_KEYUP, WM_QUIT, WM_SYSKEYDOWN, WM_SYSKEYUP,
};

const LLKHF_INJECTED: u32 = 0x10;
const VK_MASK: u16 = 0xE8; // Reserved unassigned VK used to cleanly mask Start Menu on pure Win tap

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HotkeyEvent {
    ToggleLaunchpad,
    ToggleSwitcher,
    ToggleStageWall,
    StartColorPicker,
    ToggleTaskbar,
    SnapLeft,
    SnapRight,
    SnapTop,
    SnapBottom,
    SnapCenter,
    SnapMaximize,
    PinActiveTop,
    VolumeUp,
    VolumeDown,
    VolumeMute,
    WinTap,
    WinA,
    /// Win+D ("show desktop") — observed, never swallowed. The shell raises its wallpaper host
    /// over HWND_BOTTOM widgets asynchronously, so the app uses this to re-anchor widgets promptly.
    ShowDesktop,
}

/// Shared with the preferences editor so its conflicts match the actions dispatched here.
#[inline]
pub fn window_snap_event(key: ParsedHotkey) -> Option<HotkeyEvent> {
    if key.win || !key.ctrl || !key.alt || key.shift {
        return None;
    }
    match key.vk {
        x if x == VK_LEFT.0 => Some(HotkeyEvent::SnapLeft),
        x if x == VK_RIGHT.0 => Some(HotkeyEvent::SnapRight),
        x if x == VK_UP.0 => Some(HotkeyEvent::SnapTop),
        x if x == VK_DOWN.0 => Some(HotkeyEvent::SnapBottom),
        x if x == b'C' as u16 => Some(HotkeyEvent::SnapCenter),
        x if x == VK_RETURN.0 => Some(HotkeyEvent::SnapMaximize),
        x if x == b'T' as u16 => Some(HotkeyEvent::PinActiveTop),
        _ => None,
    }
}

enum MaskCmd {
    MaskOnly,
    MaskAndWinUp(u16),
}

#[derive(Default)]
struct HookState {
    win_down: bool,
    other_key: bool,
    win_down_at: Option<Instant>,
    swallowed_key: u16,
    swallowed_hotkey_vk: u16,
    /// Latched while `D` is physically held, so the Win+D edge fires once instead of on every
    /// keyboard auto-repeat (~30 ms). Repeats used to extend the Z-order burst indefinitely,
    /// which kept the UI awake at 60 Hz after the gesture had already settled.
    d_down: bool,
}

#[derive(Debug, Clone, Copy)]
struct CompiledHotkeys {
    launchpad: Option<ParsedHotkey>,
    switcher: Option<ParsedHotkey>,
    stage_wall: Option<ParsedHotkey>,
    color_picker: Option<ParsedHotkey>,
    toggle_taskbar: Option<ParsedHotkey>,
    window_snap_enabled: bool,
}

impl Default for CompiledHotkeys {
    fn default() -> Self {
        Self::from_config(&KeysConfig::default())
    }
}

impl CompiledHotkeys {
    fn from_config(keys: &KeysConfig) -> Self {
        let compile = |b: &macdesk_core::config::HotkeyBinding| -> Option<ParsedHotkey> {
            if b.enabled {
                parse_hotkey_combo(&b.combo)
            } else {
                None
            }
        };
        Self {
            launchpad: compile(&keys.launchpad),
            switcher: compile(&keys.switcher),
            stage_wall: compile(&keys.stage_wall),
            color_picker: compile(&keys.color_picker),
            toggle_taskbar: compile(&keys.toggle_taskbar),
            window_snap_enabled: keys.window_snap_enabled,
        }
    }

    #[inline]
    fn matches(
        slot: Option<ParsedHotkey>,
        win: bool,
        ctrl: bool,
        alt: bool,
        shift: bool,
        vk: u16,
    ) -> bool {
        slot.is_some_and(|h| {
            h.vk == vk && h.win == win && h.ctrl == ctrl && h.alt == alt && h.shift == shift
        })
    }
}

static HOOK_TX: OnceLock<Mutex<Option<Sender<HotkeyEvent>>>> = OnceLock::new();
static MASK_TX: OnceLock<Mutex<Option<Sender<MaskCmd>>>> = OnceLock::new();
static STATE: OnceLock<Mutex<HookState>> = OnceLock::new();
static COMPILED_HOTKEYS: OnceLock<Mutex<CompiledHotkeys>> = OnceLock::new();

static INTERCEPT_VOL: AtomicBool = AtomicBool::new(true);
static INTERCEPT_WIN_TAP: AtomicBool = AtomicBool::new(false);
static INTERCEPT_WIN_A: AtomicBool = AtomicBool::new(false);
static GLOBAL_HOTKEYS_ENABLED: AtomicBool = AtomicBool::new(true);
static RECORDING_HOTKEY: AtomicBool = AtomicBool::new(false);
static FULLSCREEN_BYPASS: AtomicBool = AtomicBool::new(false);
static NATIVE_COMPATIBILITY_BYPASS: AtomicBool = AtomicBool::new(false);
static WAKE_HWND: AtomicIsize = AtomicIsize::new(0);
static WAKE_MSG: AtomicU32 = AtomicU32::new(0);
static HOOK_THREAD_ID: AtomicU32 = AtomicU32::new(0);

/// Deadline of the tight re-anchor window, as milliseconds since `BURST_EPOCH`.
///
/// Set by the keyboard hook at the exact Win+D instant, read by the main loop so the probe starts
/// immediately even if the hotkey channel event is coalesced/delayed. Deliberately a plain atomic:
/// the hook must never touch a lock (see above).
static SHOW_DESKTOP_BURST_DEADLINE: AtomicI64 = AtomicI64::new(0);
static BURST_EPOCH: OnceLock<Instant> = OnceLock::new();

#[inline]
fn burst_now_ms() -> i64 {
    BURST_EPOCH.get_or_init(Instant::now).elapsed().as_millis() as i64
}

/// Main-loop side: true while the shell's show-desktop Z-order transition is still settling.
pub fn show_desktop_burst_active() -> bool {
    SHOW_DESKTOP_BURST_DEADLINE.load(Ordering::Relaxed) > burst_now_ms()
}

pub(crate) fn arm_show_desktop_burst() {
    // Arm the tight probe window from inside the hook thread — no channel round-trip. Widgets
    // stay in the desktop layer throughout, so the hook never promotes them above applications.
    SHOW_DESKTOP_BURST_DEADLINE.store(burst_now_ms() + 1200, Ordering::Relaxed);
}

pub fn set_hotkey_wake_target(hwnd: isize, msg: u32) {
    WAKE_HWND.store(hwnd, Ordering::Relaxed);
    WAKE_MSG.store(msg, Ordering::Relaxed);
}

/// Temporarily pauses global hotkey interception while the user is recording a custom
/// key combination inside Preferences so their chosen shortcut reaches the recorder cleanly.
pub fn set_hotkey_recording(recording: bool) {
    RECORDING_HOTKEY.store(recording, Ordering::Relaxed);
}

/// Pauses custom global hotkey interception while an exclusive fullscreen app/game is active.
pub fn set_fullscreen_bypass(bypass: bool) {
    FULLSCREEN_BYPASS.store(bypass, Ordering::Relaxed);
}

pub fn set_native_compatibility_bypass(bypass: bool) {
    NATIVE_COMPATIBILITY_BYPASS.store(bypass, Ordering::Relaxed);
}

fn hook_state() -> &'static Mutex<HookState> {
    STATE.get_or_init(|| Mutex::new(HookState::default()))
}

/// Clears latched modifier/swallow state (called on desktop session unlock / power resume).
pub fn reset_hook_state() {
    if let Some(lock) = STATE.get() {
        *lock.lock() = HookState::default();
    }
}

#[test]
fn session_reset_rearms_win_d_and_clears_swallowed_keys() {
    *hook_state().lock() = HookState {
        win_down: true,
        other_key: true,
        win_down_at: Some(Instant::now()),
        swallowed_key: b'A' as u16,
        swallowed_hotkey_vk: b'B' as u16,
        d_down: true,
    };
    reset_hook_state();
    let state = hook_state().lock();
    assert!(!state.win_down && !state.other_key && !state.d_down);
    assert!(state.win_down_at.is_none());
    assert_eq!(state.swallowed_key, 0);
    assert_eq!(state.swallowed_hotkey_vk, 0);
}

/// Unhooks `WH_KEYBOARD_LL` and exits the hook & mask threads cleanly on shutdown.
pub fn stop_keyboard_hook_thread() {
    let tid = HOOK_THREAD_ID.swap(0, Ordering::SeqCst);
    if tid != 0 {
        unsafe {
            let _ = PostThreadMessageW(tid, WM_QUIT, WPARAM(0), LPARAM(0));
        }
    }
    if let Some(lock) = MASK_TX.get() {
        *lock.lock() = None;
    }
    if let Some(lock) = HOOK_TX.get() {
        *lock.lock() = None;
    }
}

/// Returns live `(ctrl, alt, shift)` modifier key state for the Settings shortcut recorder.
pub fn current_modifier_state() -> (bool, bool, bool) {
    let (_, ctrl, alt, shift) = current_modifier_state_with_win();
    (ctrl, alt, shift)
}

/// Returns live `(win, ctrl, alt, shift)` modifier state for shortcut recording.
pub fn current_modifier_state_with_win() -> (bool, bool, bool, bool) {
    (
        key_down(VK_LWIN.0 as i32) || key_down(VK_RWIN.0 as i32),
        key_down(VK_CONTROL.0 as i32),
        key_down(VK_MENU.0 as i32),
        key_down(VK_SHIFT.0 as i32),
    )
}

fn key_down(vk: i32) -> bool {
    unsafe { (GetAsyncKeyState(vk) as u16 & 0x8000) != 0 }
}

fn send_key_inputs(items: &[(u16, bool)]) {
    let inputs: Vec<INPUT> = items
        .iter()
        .map(|&(vk, up)| INPUT {
            r#type: INPUT_KEYBOARD,
            Anonymous: INPUT_0 {
                ki: KEYBDINPUT {
                    wVk: VIRTUAL_KEY(vk),
                    wScan: 0,
                    dwFlags: if up {
                        KEYEVENTF_KEYUP
                    } else {
                        KEYBD_EVENT_FLAGS(0)
                    },
                    time: 0,
                    dwExtraInfo: 0,
                },
            },
        })
        .collect();
    unsafe {
        let _ = SendInput(&inputs, std::mem::size_of::<INPUT>() as i32);
    }
}

fn emit(ev: HotkeyEvent) {
    if let Some(lock) = HOOK_TX.get() {
        if let Some(tx) = lock.lock().as_ref() {
            let _ = tx.try_send(ev);
        }
    }
    let h = WAKE_HWND.load(Ordering::Relaxed);
    let m = WAKE_MSG.load(Ordering::Relaxed);
    if h != 0 && m != 0 {
        unsafe {
            let _ = PostMessageW(Some(HWND(h as *mut _)), m, WPARAM(0), LPARAM(0));
        }
    }
}

fn enqueue_mask(cmd: MaskCmd) {
    if let Some(lock) = MASK_TX.get() {
        if let Some(tx) = lock.lock().as_ref() {
            let _ = tx.try_send(cmd);
        }
    }
}

unsafe extern "system" fn ll_keyboard_proc(code: i32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    unsafe {
        if code >= 0 {
            let kb = &*(lparam.0 as *const KBDLLHOOKSTRUCT);
            let injected = (kb.flags.0 & LLKHF_INJECTED) != 0;

            let vk = kb.vkCode as u16;
            let msg = wparam.0 as u32;
            let is_down = msg == WM_KEYDOWN || msg == WM_SYSKEYDOWN;
            let is_up = msg == WM_KEYUP || msg == WM_SYSKEYUP;

            // Let Windows and accessibility tools handle synthetic input. Never mix it
            // into physical modifier state or promote widgets on another app's request.
            if injected {
                return CallNextHookEx(None, code, wparam, lparam);
            }
            if NATIVE_COMPATIBILITY_BYPASS.load(Ordering::Relaxed) {
                {
                    let mut state = hook_state().lock();
                    state.win_down = false;
                    state.other_key = false;
                    state.win_down_at = None;
                    state.d_down = false;
                    if is_up && (state.swallowed_key == vk || state.swallowed_hotkey_vk == vk) {
                        state.swallowed_key = 0;
                        state.swallowed_hotkey_vk = 0;
                        return LRESULT(1);
                    }
                }
                return CallNextHookEx(None, code, wparam, lparam);
            }
            let win = key_down(VK_LWIN.0 as i32) || key_down(VK_RWIN.0 as i32);
            let alt = key_down(VK_MENU.0 as i32);
            let ctrl = key_down(VK_CONTROL.0 as i32);
            let shift = key_down(VK_SHIFT.0 as i32);

            // 1. Hardware Volume Keys (swallow both Down & Up cleanly when enabled)
            if INTERCEPT_VOL.load(Ordering::Relaxed)
                && (vk == VK_VOLUME_UP.0 || vk == VK_VOLUME_DOWN.0 || vk == VK_VOLUME_MUTE.0)
                && !ctrl
                && !alt
                && !key_down(VK_LWIN.0 as i32)
                && !key_down(VK_RWIN.0 as i32)
            {
                if is_down {
                    if vk == VK_VOLUME_UP.0 {
                        emit(HotkeyEvent::VolumeUp);
                    } else if vk == VK_VOLUME_DOWN.0 {
                        emit(HotkeyEvent::VolumeDown);
                    } else {
                        emit(HotkeyEvent::VolumeMute);
                    }
                }
                if is_down || is_up {
                    return LRESULT(1);
                }
            }

            // 2. Win Key Pure-Tap vs Win+Combo State Machine (zero broken Win+D / Win+E / Win+Shift+S!)
            let st_lock = hook_state();

            if vk == VK_LWIN.0 || vk == VK_RWIN.0 {
                let mut st = st_lock.lock();
                if is_down {
                    if !st.win_down {
                        st.win_down = true;
                        st.other_key = false;
                        st.win_down_at = Some(Instant::now());
                    }
                } else if is_up {
                    let no_mods = !ctrl && !alt && !shift;
                    let elapsed_ms = st
                        .win_down_at
                        .map(|t| t.elapsed().as_millis())
                        .unwrap_or(9999);
                    let pure_tap = st.win_down
                        && !st.other_key
                        && no_mods
                        && !FULLSCREEN_BYPASS.load(Ordering::Relaxed)
                        && INTERCEPT_WIN_TAP.load(Ordering::Relaxed);
                    st.win_down = false;
                    st.other_key = false;
                    st.win_down_at = None;
                    st.d_down = false;
                    drop(st);
                    if pure_tap {
                        enqueue_mask(MaskCmd::MaskAndWinUp(vk));
                        if elapsed_ms < 750 {
                            emit(HotkeyEvent::WinTap);
                        }
                        return LRESULT(1);
                    }
                }
                return CallNextHookEx(None, code, wparam, lparam);
            }

            {
                let mut st = st_lock.lock();
                let stale_win = st
                    .win_down_at
                    .is_some_and(|t| t.elapsed() > Duration::from_secs(10));
                if st.win_down
                    && (stale_win || (!key_down(VK_LWIN.0 as i32) && !key_down(VK_RWIN.0 as i32)))
                {
                    st.win_down = false;
                    st.other_key = false;
                    st.win_down_at = None;
                    st.swallowed_key = 0;
                    st.d_down = false;
                }
                // Re-arm the Win+D edge as soon as D is released (holding it must not re-fire).
                if is_up && vk == b'D' as u16 {
                    st.d_down = false;
                }
                if is_up && st.swallowed_key != 0 && vk == st.swallowed_key {
                    st.swallowed_key = 0;
                    return LRESULT(1);
                }
                if is_up && st.swallowed_hotkey_vk != 0 && vk == st.swallowed_hotkey_vk {
                    st.swallowed_hotkey_vk = 0;
                    return LRESULT(1);
                }
                if is_down && st.swallowed_hotkey_vk != 0 && vk == st.swallowed_hotkey_vk {
                    // Swallow keyboard auto-repeat while a global hotkey is held down!
                    return LRESULT(1);
                }
                if st.win_down && is_down {
                    st.other_key = true;
                    // A user-configured Win+... shortcut takes precedence over the matching
                    // Windows shell command. Swallow this key's down/up pair while leaving the
                    // Win key itself alone so other unconfigured Win combinations remain native.
                    if !RECORDING_HOTKEY.load(Ordering::Relaxed)
                        && !FULLSCREEN_BYPASS.load(Ordering::Relaxed)
                        && GLOBAL_HOTKEYS_ENABLED.load(Ordering::Relaxed)
                    {
                        let hk = *COMPILED_HOTKEYS
                            .get_or_init(|| Mutex::new(CompiledHotkeys::default()))
                            .lock();
                        let ev = if CompiledHotkeys::matches(
                            hk.launchpad, win, ctrl, alt, shift, vk,
                        ) {
                            Some(HotkeyEvent::ToggleLaunchpad)
                        } else if CompiledHotkeys::matches(
                            hk.switcher, win, ctrl, alt, shift, vk,
                        ) {
                            Some(HotkeyEvent::ToggleSwitcher)
                        } else if CompiledHotkeys::matches(
                            hk.stage_wall, win, ctrl, alt, shift, vk,
                        ) {
                            Some(HotkeyEvent::ToggleStageWall)
                        } else if CompiledHotkeys::matches(
                            hk.color_picker, win, ctrl, alt, shift, vk,
                        ) {
                            Some(HotkeyEvent::StartColorPicker)
                        } else if CompiledHotkeys::matches(
                            hk.toggle_taskbar, win, ctrl, alt, shift, vk,
                        ) {
                            Some(HotkeyEvent::ToggleTaskbar)
                        } else if hk.window_snap_enabled {
                            window_snap_event(ParsedHotkey {
                                win,
                                ctrl,
                                alt,
                                shift,
                                vk,
                            })
                        } else {
                            None
                        };
                        if let Some(event) = ev {
                            st.swallowed_hotkey_vk = vk;
                            drop(st);
                            emit(event);
                            return LRESULT(1);
                        }
                    }
                    // Win+D: arm the short desktop-layer re-anchor burst before the shell raises
                    // its wallpaper host. Widgets themselves never enter the topmost band.
                    // Edge-triggered: holding the combo repeats `D` keydown every ~30 ms, and each
                    // repeat must not push the burst deadline out again.
                    let d_edge = vk == b'D' as u16 && !st.d_down;
                    if vk == b'D' as u16 {
                        st.d_down = true;
                    }
                    if d_edge && !shift && !ctrl && !alt {
                        arm_show_desktop_burst();
                    }
                    if st.swallowed_key != 0 && vk == st.swallowed_key {
                        return LRESULT(1);
                    }
                    if !shift
                        && !ctrl
                        && !alt
                        && vk == b'A' as u16
                        && !RECORDING_HOTKEY.load(Ordering::Relaxed)
                        && !FULLSCREEN_BYPASS.load(Ordering::Relaxed)
                        && INTERCEPT_WIN_A.load(Ordering::Relaxed)
                    {
                        st.swallowed_key = vk;
                        drop(st);
                        enqueue_mask(MaskCmd::MaskOnly);
                        emit(HotkeyEvent::WinA);
                        return LRESULT(1);
                    }
                    // Issue #19: Win+D raises the shell wallpaper host above the widgets. Observe it
                    // (never swallow — the OS must still show the desktop) so the app can re-anchor
                    // the desktop layer immediately instead of waiting for the slow periodic probe.
                    // Only the first keydown of the gesture. Repeats would keep re-arming the
                    // main loop's 1.2 s desktop-layer re-anchor burst.
                    if d_edge && !shift && !ctrl && !alt {
                        emit(HotkeyEvent::ShowDesktop);
                    }
                    // Let all other Win+Key combos (Win+D, Win+E, Win+R, Win+Shift+S...) pass natively!
                    return CallNextHookEx(None, code, wparam, lparam);
                }
            }

            // 3. MacDesk Global Hotkeys (fully toggleable & user-customizable!)
            if is_down
                && !RECORDING_HOTKEY.load(Ordering::Relaxed)
                && !FULLSCREEN_BYPASS.load(Ordering::Relaxed)
                && GLOBAL_HOTKEYS_ENABLED.load(Ordering::Relaxed)
            {
                let hk = *COMPILED_HOTKEYS
                    .get_or_init(|| Mutex::new(CompiledHotkeys::default()))
                    .lock();
                let mut ev: Option<HotkeyEvent> = None;
                if CompiledHotkeys::matches(hk.launchpad, false, ctrl, alt, shift, vk) {
                    ev = Some(HotkeyEvent::ToggleLaunchpad);
                } else if CompiledHotkeys::matches(hk.switcher, false, ctrl, alt, shift, vk) {
                    ev = Some(HotkeyEvent::ToggleSwitcher);
                } else if CompiledHotkeys::matches(hk.stage_wall, false, ctrl, alt, shift, vk) {
                    ev = Some(HotkeyEvent::ToggleStageWall);
                } else if CompiledHotkeys::matches(hk.color_picker, false, ctrl, alt, shift, vk) {
                    ev = Some(HotkeyEvent::StartColorPicker);
                } else if CompiledHotkeys::matches(hk.toggle_taskbar, false, ctrl, alt, shift, vk) {
                    ev = Some(HotkeyEvent::ToggleTaskbar);
                } else if hk.window_snap_enabled {
                    ev = window_snap_event(ParsedHotkey {
                        win: false,
                        ctrl,
                        alt,
                        shift,
                        vk,
                    });
                }

                if let Some(event) = ev {
                    st_lock.lock().swallowed_hotkey_vk = vk;
                    if alt {
                        // Mask pure Alt release so the foreground app doesn't focus its Win32 menu bar.
                        enqueue_mask(MaskCmd::MaskOnly);
                    }
                    emit(event);
                    return LRESULT(1);
                }
            }
        }
        CallNextHookEx(None, code, wparam, lparam)
    }
}

pub fn configure_hotkeys(intercept_vol: bool, keys: &KeysConfig) {
    INTERCEPT_VOL.store(intercept_vol, Ordering::Relaxed);
    INTERCEPT_WIN_TAP.store(keys.win_key_action != "none", Ordering::Relaxed);
    INTERCEPT_WIN_A.store(keys.intercept_win_a, Ordering::Relaxed);
    GLOBAL_HOTKEYS_ENABLED.store(keys.global_enabled, Ordering::Relaxed);
    let compiled = CompiledHotkeys::from_config(keys);
    let lock = COMPILED_HOTKEYS.get_or_init(|| Mutex::new(CompiledHotkeys::default()));
    *lock.lock() = compiled;
}

/// Spawns:
/// 1) Dedicated ultra-fast Win32 message thread for `WH_KEYBOARD_LL` (<5µs callback),
/// 2) Dedicated async `SendInput` mask thread so `SendInput` never blocks or re-enters inside the hook.
pub fn spawn_keyboard_hook_thread(tx: Sender<HotkeyEvent>) {
    let lock = HOOK_TX.get_or_init(|| Mutex::new(None));
    *lock.lock() = Some(tx);

    let (mtx, mrx) = unbounded::<MaskCmd>();
    let mlock = MASK_TX.get_or_init(|| Mutex::new(None));
    *mlock.lock() = Some(mtx);

    std::thread::Builder::new()
        .name("macdesk-keymask".into())
        .spawn(move || {
            while let Ok(cmd) = mrx.recv() {
                match cmd {
                    MaskCmd::MaskOnly => {
                        send_key_inputs(&[(VK_MASK, false), (VK_MASK, true)]);
                    }
                    MaskCmd::MaskAndWinUp(win_vk) => {
                        send_key_inputs(&[(VK_MASK, false), (VK_MASK, true), (win_vk, true)]);
                    }
                }
            }
        })
        .ok();

    std::thread::Builder::new()
        .name("macdesk-keyhook".into())
        .spawn(move || unsafe {
            // Keep WH_KEYBOARD_LL thread above normal so system-wide keyboard responsiveness
            // NEVER hitches even while background apps or startup tasks are busy!
            HOOK_THREAD_ID.store(GetCurrentThreadId(), Ordering::SeqCst);
            let _ = SetThreadPriority(GetCurrentThread(), THREAD_PRIORITY_ABOVE_NORMAL);
            let Ok(hook) = SetWindowsHookExW(WH_KEYBOARD_LL, Some(ll_keyboard_proc), None, 0)
            else {
                HOOK_THREAD_ID.store(0, Ordering::SeqCst);
                return;
            };
            let mut msg = MSG::default();
            while GetMessageW(&mut msg, None, 0, 0).as_bool() {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
            let _ = UnhookWindowsHookEx(hook);
            HOOK_THREAD_ID.store(0, Ordering::SeqCst);
        })
        .ok();
}
