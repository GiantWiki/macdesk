use crate::traybridge::native_tray_name_matches;
use crate::util::to_wide;
use macdesk_core::logger::Logger;
use macdesk_core::state::TrayAppItem;
use parking_lot::Mutex;
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{HWND, LPARAM, WPARAM};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx, CoUninitialize,
};
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::Input::KeyboardAndMouse::IsWindowEnabled;
use windows::Win32::UI::WindowsAndMessaging::{
    BM_CLICK, FindWindowExW, GetDlgCtrlID, GetWindowThreadProcessId, IsWindowVisible,
    SMTO_ABORTIFHUNG, SMTO_BLOCK, SW_HIDE, SendMessageTimeoutW, ShowWindowAsync,
};
use windows::core::{Interface, PCWSTR};

enum Lookup<T> {
    Found(T),
    Missing,
    Ambiguous,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum OverflowReveal {
    Unavailable,
    AlreadyVisible,
    Requested,
}

trait TrayAccess {
    type Icon;
    fn lookup(&mut self, item: &TrayAppItem) -> Lookup<Self::Icon>;
    fn reveal_overflow(&mut self, explicit: bool) -> OverflowReveal;
    fn dismiss_overflow(&mut self);
    fn invoke(&mut self, icon: Self::Icon, right: bool) -> bool;
    fn settle(&mut self) {}
}

fn dispatch<A: TrayAccess>(access: &mut A, item: &TrayAppItem, right: bool) -> bool {
    match access.lookup(item) {
        Lookup::Found(icon) => return access.invoke(icon, right),
        Lookup::Ambiguous => return false,
        Lookup::Missing => {}
    }
    let reveal = access.reveal_overflow(false);
    if reveal == OverflowReveal::Unavailable {
        return false;
    }
    // Explorer 26H2 can acknowledge the chevron click before the XAML overflow
    // window is visible, especially after a hidden taskbar has just been restored.
    // Give the shell enough settling time before declaring the reveal unavailable.
    for attempt in 0..24 {
        if attempt > 0 {
            access.settle();
        }
        match access.lookup(item) {
            Lookup::Found(icon) => {
                if access.invoke(icon, right) {
                    return true;
                }
                break;
            }
            Lookup::Ambiguous => break,
            Lookup::Missing => {}
        }
    }
    if reveal == OverflowReveal::Requested {
        access.dismiss_overflow();
    }
    false
}

fn is_chevron(class: &str, id: &str, name: &str) -> bool {
    class == "SystemTray.ChevronIconView"
        || id == "NotificationChevron"
        || (class == "Button" && id == "1502")
        || ((id == "SystemTrayIcon" || class == "Button")
            && matches!(
                name.trim(),
                "Notification Chevron"
                    | "NotificationChevron"
                    | "通知 Chevron"
                    | "Show hidden icons"
                    | "显示隐藏的图标"
                    | "显示隐藏图标"
                    | "隐藏的图标菜单"
            ))
}

const OVERFLOW_CLASSES: [&str; 2] = [
    "NotifyIconOverflowWindow",
    "TopLevelWindowForOverflowXamlIsland",
];

fn primary_taskbar() -> Option<HWND> {
    let class = to_wide("Shell_TrayWnd");
    unsafe { FindWindowExW(None, None, PCWSTR(class.as_ptr()), PCWSTR::null()).ok() }
}

fn primary_taskbar_visible() -> bool {
    primary_taskbar().is_some_and(|hwnd| unsafe { IsWindowVisible(hwnd).as_bool() })
}

fn visible_overflow() -> Option<HWND> {
    unsafe {
        let mut shell_pid = 0;
        GetWindowThreadProcessId(primary_taskbar()?, Some(&mut shell_pid));
        if shell_pid == 0 {
            return None;
        }
        for class in OVERFLOW_CLASSES {
            let class = to_wide(class);
            let mut previous = None;
            for _ in 0..16 {
                let Ok(hwnd) = FindWindowExW(None, previous, PCWSTR(class.as_ptr()), PCWSTR::null())
                else {
                    break;
                };
                previous = Some(hwnd);
                if IsWindowVisible(hwnd).as_bool() {
                    let mut pid = 0;
                    GetWindowThreadProcessId(hwnd, Some(&mut pid));
                    if pid == shell_pid {
                        return Some(hwnd);
                    }
                }
            }
        }
        None
    }
}

fn classic_chevron() -> Option<HWND> {
    unsafe {
        let notify = to_wide("TrayNotifyWnd");
        let button = to_wide("Button");
        let shell = primary_taskbar()?;
        let notify =
            FindWindowExW(Some(shell), None, PCWSTR(notify.as_ptr()), PCWSTR::null()).ok()?;
        let mut shell_pid = 0;
        GetWindowThreadProcessId(shell, Some(&mut shell_pid));
        let mut previous = None;
        for _ in 0..16 {
            let candidate = FindWindowExW(
                Some(notify),
                previous,
                PCWSTR(button.as_ptr()),
                PCWSTR::null(),
            )
            .ok()?;
            previous = Some(candidate);
            let mut pid = 0;
            GetWindowThreadProcessId(candidate, Some(&mut pid));
            if GetDlgCtrlID(candidate) == 1502
                && pid == shell_pid
                && shell_pid != 0
                && IsWindowEnabled(candidate).as_bool()
            {
                return Some(candidate);
            }
        }
        None
    }
}

fn click_classic_chevron(button: HWND) -> bool {
    unsafe {
        let mut result = 0;
        SendMessageTimeoutW(
            button,
            BM_CLICK,
            WPARAM(0),
            LPARAM(0),
            SMTO_ABORTIFHUNG | SMTO_BLOCK,
            300,
            Some(&mut result),
        )
        .0 != 0
    }
}

struct UiaTrayAccess {
    automation: IUIAutomation,
    deadline: Instant,
    logger: Option<Arc<Logger>>,
}

impl UiaTrayAccess {
    unsafe fn tray_ancestor(&self, element: &IUIAutomationElement) -> bool {
        unsafe {
            let Ok(walker) = self.automation.RawViewWalker() else {
                return false;
            };
            let mut current = element.clone();
            for _ in 0..16 {
                let class = current
                    .CurrentClassName()
                    .map(|name| name.to_string())
                    .unwrap_or_default();
                if class.starts_with("SystemTray.") || class == "TrayNotifyWnd" {
                    return true;
                }
                let Ok(parent) = walker.GetParentElement(&current) else {
                    return false;
                };
                current = parent;
            }
            false
        }
    }

    unsafe fn find(&self, item: Option<&TrayAppItem>) -> Vec<IUIAutomationElement> {
        unsafe {
            let Ok(condition) = self.automation.CreateTrueCondition() else {
                return Vec::new();
            };
            let Ok(cache) = self.automation.CreateCacheRequest() else {
                return Vec::new();
            };
            for property in [
                UIA_NamePropertyId,
                UIA_ClassNamePropertyId,
                UIA_AutomationIdPropertyId,
                UIA_ControlTypePropertyId,
            ] {
                if cache.AddProperty(property).is_err() {
                    return Vec::new();
                }
            }
            let mut matches: Vec<IUIAutomationElement> = Vec::new();
            for (root_class, overflow) in [
                ("Shell_TrayWnd", false),
                (OVERFLOW_CLASSES[0], true),
                (OVERFLOW_CLASSES[1], true),
                ("XamlExplorerHostIslandWindow", false),
                ("XamlExplorerHostIslandWindow_WASDK", false),
            ] {
                let class = to_wide(root_class);
                let mut previous = None;
                for _ in 0..16 {
                    if Instant::now() >= self.deadline {
                        return Vec::new();
                    }
                    let Ok(hwnd) =
                        FindWindowExW(None, previous, PCWSTR(class.as_ptr()), PCWSTR::null())
                    else {
                        break;
                    };
                    previous = Some(hwnd);
                    if let Some(log) = &self.logger {
                        log.debug(
                            "tray",
                            format!(
                                "UIA root={root_class} visible={}",
                                IsWindowVisible(hwnd).as_bool()
                            ),
                        );
                    }
                    if overflow && !IsWindowVisible(hwnd).as_bool() {
                        continue;
                    }
                    let root = match self.automation.ElementFromHandle(hwnd) {
                        Ok(root) => root,
                        Err(error) => {
                            if let Some(log) = &self.logger {
                                log.debug(
                                    "tray",
                                    format!("UIA ElementFromHandle {root_class}: {error}"),
                                );
                            }
                            continue;
                        }
                    };
                    let elements =
                        match root.FindAllBuildCache(TreeScope_Descendants, &condition, &cache) {
                            Ok(elements) => elements,
                            Err(error) => {
                                if let Some(log) = &self.logger {
                                    log.debug("tray", format!("UIA FindAll {root_class}: {error}"));
                                }
                                continue;
                            }
                        };
                    let count = elements.Length().unwrap_or(0);
                    if let Some(log) = &self.logger {
                        log.debug("tray", format!("UIA root={root_class} elements={count}"));
                    }
                    if count > 2048 {
                        continue;
                    }
                    for index in 0..count {
                        if Instant::now() >= self.deadline {
                            return Vec::new();
                        }
                        let Ok(element) = elements.GetElement(index) else {
                            continue;
                        };
                        let control_type = element.CachedControlType().ok();
                        let class = element
                            .CachedClassName()
                            .map(|s| s.to_string())
                            .unwrap_or_default();
                        if control_type != Some(UIA_ButtonControlTypeId)
                            && !(control_type == Some(UIA_CustomControlTypeId)
                                && class.starts_with("SystemTray."))
                        {
                            continue;
                        }
                        let name = element
                            .CachedName()
                            .map(|s| s.to_string())
                            .unwrap_or_default();
                        let id = element
                            .CachedAutomationId()
                            .map(|s| s.to_string())
                            .unwrap_or_default();
                        let wanted = if let Some(item) = item {
                            native_tray_name_matches(&name, item)
                        } else {
                            is_chevron(&class, &id, &name)
                        };
                        if item.is_none() {
                            if let Some(log) = &self.logger {
                                log.debug("tray", format!("UIA candidate class={class:?} id={id:?} name={name:?} wanted={wanted}"));
                            }
                        }
                        if !wanted || (!overflow && !self.tray_ancestor(&element)) {
                            continue;
                        }
                        if !matches.iter().any(|previous| {
                            self.automation
                                .CompareElements(previous, &element)
                                .is_ok_and(|same| same.as_bool())
                        }) {
                            matches.push(element);
                        }
                    }
                }
            }
            matches
        }
    }
}

impl TrayAccess for UiaTrayAccess {
    type Icon = IUIAutomationElement;
    fn lookup(&mut self, item: &TrayAppItem) -> Lookup<Self::Icon> {
        let mut matches = unsafe { self.find(Some(item)) };
        match matches.len() {
            0 => Lookup::Missing,
            1 => Lookup::Found(matches.pop().unwrap()),
            _ => Lookup::Ambiguous,
        }
    }
    fn reveal_overflow(&mut self, explicit: bool) -> OverflowReveal {
        if Instant::now() >= self.deadline {
            return OverflowReveal::Unavailable;
        }
        if visible_overflow().is_some() {
            return OverflowReveal::AlreadyVisible;
        }
        if !explicit
            && !primary_taskbar().is_some_and(|bar| unsafe { IsWindowVisible(bar).as_bool() })
        {
            return OverflowReveal::Unavailable;
        }
        unsafe {
            // Explorer can put the classic popup at the screen origin if its anchor is hidden.
            // The explicit action restores the taskbar separately before it asks to open it.
            if let Some(button) = classic_chevron() {
                let clicked = click_classic_chevron(button);
                if let Some(log) = &self.logger {
                    log.debug("tray", format!("classic chevron clicked={clicked}"));
                }
                return if clicked {
                    OverflowReveal::Requested
                } else {
                    OverflowReveal::Unavailable
                };
            }
            let mut matches = self.find(None);
            if let Some(log) = &self.logger {
                log.debug("tray", format!("UIA chevron matches={}", matches.len()));
            }
            if matches.len() != 1 {
                return OverflowReveal::Unavailable;
            }
            let chevron = matches.pop().unwrap();
            if Instant::now() >= self.deadline {
                return OverflowReveal::Unavailable;
            }
            if visible_overflow().is_some() {
                return OverflowReveal::AlreadyVisible;
            }
            if let Ok(pattern) = chevron.GetCurrentPatternAs::<IUIAutomationExpandCollapsePattern>(
                UIA_ExpandCollapsePatternId,
            ) {
                if pattern.CurrentExpandCollapseState().ok() == Some(ExpandCollapseState_Expanded) {
                    return OverflowReveal::AlreadyVisible;
                }
                return if pattern.Expand().is_ok() {
                    OverflowReveal::Requested
                } else {
                    OverflowReveal::Unavailable
                };
            }
            // Invoke only once: repeated toggles would close an overflow that just opened.
            let invoked = chevron
                .GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
                .is_ok_and(|pattern| pattern.Invoke().is_ok());
            if let Some(log) = &self.logger {
                log.debug("tray", format!("UIA chevron invoked={invoked}"));
            }
            if invoked {
                OverflowReveal::Requested
            } else {
                OverflowReveal::Unavailable
            }
        }
    }
    fn dismiss_overflow(&mut self) {
        if let Some(hwnd) = visible_overflow() {
            // Post the visibility change without waiting on Explorer's UI thread.
            unsafe { let _ = ShowWindowAsync(hwnd, SW_HIDE); }
        }
    }
    fn invoke(&mut self, icon: Self::Icon, right: bool) -> bool {
        if Instant::now() >= self.deadline {
            return false;
        }
        unsafe {
            if right {
                return icon
                    .cast::<IUIAutomationElement3>()
                    .is_ok_and(|element| element.ShowContextMenu().is_ok());
            }
            if let Ok(pattern) =
                icon.GetCurrentPatternAs::<IUIAutomationInvokePattern>(UIA_InvokePatternId)
            {
                return pattern.Invoke().is_ok();
            }
            icon.GetCurrentPatternAs::<IUIAutomationLegacyIAccessiblePattern>(
                UIA_LegacyIAccessiblePatternId,
            )
            .is_ok_and(|pattern| pattern.DoDefaultAction().is_ok())
        }
    }
    fn settle(&mut self) {
        std::thread::sleep(std::time::Duration::from_millis(50));
    }
}

// UI Automation belongs on a dedicated MTA thread. The command worker is STA and also
// owns disk/audio commands; an unresponsive Explorer provider must not stall that queue.
#[derive(Clone, Copy, PartialEq, Eq)]
enum TrayRequest {
    Activate(&'static str),
    Other,
}

static UIA_BUSY: Mutex<Option<TrayRequest>> = Mutex::new(None);

// None is reserved for a click that Explorer may still deliver to this client.
// A different client's request was never dispatched and may use its shortcut.
fn on_uia_thread(
    request: TrayRequest,
    action: impl FnOnce() -> bool + Send + 'static,
) -> Option<bool> {
    {
        let mut busy = UIA_BUSY.lock();
        if let Some(active) = *busy {
            return if active == request && request != TrayRequest::Other {
                None
            } else {
                Some(false)
            };
        }
        *busy = Some(request);
    }
    let (sender, receiver) = std::sync::mpsc::sync_channel(1);
    let spawned = std::thread::Builder::new()
        .name("macdesk-native-tray".into())
        .spawn(move || {
            struct ResetBusy;
            impl Drop for ResetBusy {
                fn drop(&mut self) {
                    *UIA_BUSY.lock() = None;
                }
            }
            let reset = ResetBusy;
            let result = unsafe {
                if CoInitializeEx(None, COINIT_MULTITHREADED).is_ok() {
                    let result = action();
                    CoUninitialize();
                    result
                } else {
                    false
                }
            };
            drop(reset);
            let _ = sender.send(result);
        });
    if spawned.is_err() {
        *UIA_BUSY.lock() = None;
        return Some(false);
    }
    // A single in-flight request also bounds abandoned threads if a provider ignores
    // its COM timeouts. Subsequent requests fail safely instead of creating more workers.
    receiver.recv_timeout(Duration::from_secs(3)).ok()
}

pub(crate) fn invoke_native_tray_icon(item: &TrayAppItem, right: bool) -> Option<bool> {
    let item = item.clone();
    let request = crate::windows::tray_chat_group_for_exe_path(&item.exe_path)
        .filter(|_| !right)
        .map_or(TrayRequest::Other, TrayRequest::Activate);
    on_uia_thread(request, move || invoke_on_uia_thread(&item, right))
}

fn invoke_on_uia_thread(item: &TrayAppItem, right: bool) -> bool {
    unsafe {
        let deadline = Instant::now() + Duration::from_millis(2500);
        let Ok(automation) =
            CoCreateInstance::<_, IUIAutomation>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
        else {
            return false;
        };
        if let Ok(options) = automation.cast::<IUIAutomation2>() {
            let _ = options.SetConnectionTimeout(300);
            let _ = options.SetTransactionTimeout(500);
            let _ = options.SetAutoSetFocus(false);
        }
        dispatch(
            &mut UiaTrayAccess {
                automation,
                deadline,
                logger: None,
            },
            item,
            right,
        )
    }
}

pub(crate) fn reveal_native_tray_overflow(logger: Arc<Logger>) -> bool {
    on_uia_thread(TrayRequest::Other, move || reveal_on_uia_thread(logger)).unwrap_or(false)
}

/// True while the Windows overflow flyout (classic or XAML) is on screen.
pub(crate) fn native_tray_overflow_visible() -> bool {
    visible_overflow().is_some()
}

/// Hides a revealed overflow flyout. Explorer owns that window, so post the visibility change
/// asynchronously instead of waiting on its UI thread (it can be busy loading icon themes).
pub(crate) fn close_native_tray_overflow() -> bool {
    let Some(hwnd) = visible_overflow() else {
        return false;
    };
    unsafe {
        let _ = ShowWindowAsync(hwnd, SW_HIDE);
    }
    true
}

fn reveal_on_uia_thread(logger: Arc<Logger>) -> bool {
    unsafe {
        logger.debug("tray", "UIA 初始化");
        let deadline = Instant::now() + Duration::from_millis(2500);
        let Ok(automation) =
            CoCreateInstance::<_, IUIAutomation>(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)
        else {
            logger.debug("tray", "UIA 创建失败");
            return false;
        };
        if let Ok(options) = automation.cast::<IUIAutomation2>() {
            let _ = options.SetConnectionTimeout(300);
            let _ = options.SetTransactionTimeout(500);
            let _ = options.SetAutoSetFocus(false);
        }
        let mut access = UiaTrayAccess {
            automation,
            deadline,
            logger: Some(logger),
        };
        // Restoring a taskbar that MacDesk hid is asynchronous on Explorer 26H2. The
        // Shell_TrayWnd can exist while still being invisible, and a chevron request made in
        // that window only gets acknowledged without creating the XAML flyout. Wait for the
        // restored taskbar before issuing the one and only expand request. Once requested, keep
        // polling without toggling again because a second click can close a flyout that is still
        // materializing.
        let mut requested = false;
        while Instant::now() < deadline {
            if visible_overflow().is_some() {
                return true;
            }
            if !requested && primary_taskbar_visible() {
                match access.reveal_overflow(true) {
                    OverflowReveal::AlreadyVisible => return true,
                    OverflowReveal::Requested => requested = true,
                    OverflowReveal::Unavailable => {}
                }
            }
            access.settle();
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    #[test]
    fn busy_tray_suppresses_only_the_same_pending_client() {
        use std::sync::mpsc::sync_channel;
        let chat = TrayRequest::Activate("wechat");
        let (started, waiting) = sync_channel(1);
        let (release, blocked) = sync_channel(1);
        let first = std::thread::spawn(move || {
            on_uia_thread(chat, move || {
                started.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(3)).is_ok()
            })
        });
        waiting.recv_timeout(Duration::from_secs(3)).unwrap();
        assert_eq!(on_uia_thread(chat, || unreachable!()), None);
        assert_eq!(
            on_uia_thread(TrayRequest::Activate("qq"), || unreachable!()),
            Some(false)
        );
        assert_eq!(
            on_uia_thread(TrayRequest::Other, || unreachable!()),
            Some(false)
        );
        release.send(()).unwrap();
        assert_eq!(first.join().unwrap(), Some(true));
        assert_eq!(on_uia_thread(chat, || false), Some(false));
    }

    #[test]
    fn classic_explorer_chevron_is_recognized_without_relying_on_tooltip_language() {
        // Explorer's legacy notification chevron is a Button with control id 1502.
        // Its accessible name differs from its "Show hidden icons" tooltip.
        assert!(is_chevron("Button", "1502", "通知 Chevron"));
        assert!(is_chevron("Button", "1502", "Notification Chevron"));
        assert!(is_chevron("Button", "", "Notification Chevron"));
        assert!(!is_chevron("Button", "1503", "PixPin"));
        assert!(!is_chevron("ToolbarWindow32", "1502", ""));
    }

    struct Fake {
        responses: VecDeque<Lookup<u32>>,
        events: Vec<&'static str>,
    }
    impl TrayAccess for Fake {
        type Icon = u32;
        fn lookup(&mut self, _: &TrayAppItem) -> Lookup<u32> {
            self.events.push("find");
            self.responses.pop_front().unwrap_or(Lookup::Missing)
        }
        fn reveal_overflow(&mut self, _: bool) -> OverflowReveal {
            self.events.push("expand");
            OverflowReveal::Requested
        }
        fn dismiss_overflow(&mut self) {
            self.events.push("dismiss");
        }
        fn invoke(&mut self, icon: u32, right: bool) -> bool {
            assert_eq!(icon, 7);
            self.events.push(if right { "right" } else { "left" });
            true
        }
    }

    #[test]
    fn hidden_icon_expands_once_then_invokes_the_exact_icon_once() {
        let mut fake = Fake {
            responses: [Lookup::Missing, Lookup::Missing, Lookup::Found(7)].into(),
            events: vec![],
        };
        assert!(dispatch(&mut fake, &TrayAppItem::default(), true));
        assert_eq!(fake.events, ["find", "expand", "find", "find", "right"]);
    }
    #[test]
    fn visible_or_ambiguous_icon_never_toggles_overflow_or_launches_an_application() {
        let mut fake = Fake {
            responses: [Lookup::Found(7)].into(),
            events: vec![],
        };
        assert!(dispatch(&mut fake, &TrayAppItem::default(), false));
        assert_eq!(fake.events, ["find", "left"]);
        let mut fake = Fake {
            responses: [Lookup::Ambiguous].into(),
            events: vec![],
        };
        assert!(!dispatch(&mut fake, &TrayAppItem::default(), false));
        assert_eq!(fake.events, ["find"]);
    }
    #[test]
    fn missing_icon_stops_after_bounded_refreshes_without_guessing_a_target() {
        let mut fake = Fake {
            responses: VecDeque::new(),
            events: vec![],
        };
        assert!(!dispatch(&mut fake, &TrayAppItem::default(), false));
        assert_eq!(
            fake.events
                .iter()
                .filter(|&&event| event == "expand")
                .count(),
            1
        );
        assert_eq!(fake.events.last(), Some(&"dismiss"));
        // The 26H2 shell can materialize the overflow flyout late. The
        // bounded retry loop may therefore perform up to 24 lookups before
        // dismissing it, while still never guessing an unrelated icon.
        assert!(fake.events.len() <= 27);
        assert!(!is_chevron("Button", "SystemTrayIcon", "PixPin"));
        assert!(is_chevron("SystemTray.ChevronIconView", "", ""));
    }
}
