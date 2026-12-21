//! Launch through the Windows shell or a registered packaged-app identity.
//! Paths captured from running MSIX processes are not executable launch entries.
use crate::util::{from_wide_slice, to_wide};
use anyhow::{Context, Result, anyhow, bail};
use macdesk_core::dock_metrics::ScreenRect;
use std::collections::HashSet;
use std::path::Path;
use std::time::{Duration, Instant};
use windows::Win32::Foundation::{CloseHandle, ERROR_INSUFFICIENT_BUFFER, ERROR_SUCCESS, HANDLE, HWND, LPARAM, PROPERTYKEY};
use windows::Win32::Storage::Packaging::Appx::{
    GetPackagePathByFullName, GetPackagesByPackageFamily,
};
use windows::Win32::System::Com::{
    CLSCTX_LOCAL_SERVER, COINIT_APARTMENTTHREADED, COINIT_DISABLE_OLE1DDE, CoCreateInstance,
    CoInitializeEx, CoUninitialize,
};
use windows::Win32::System::Threading::GetProcessId;
use windows::Win32::UI::Shell::{
    AO_NONE, ApplicationActivationManager, IApplicationActivationManager, SEE_MASK_DOENVSUBST,
    SEE_MASK_FLAG_NO_UI, SEE_MASK_HMONITOR, SEE_MASK_NOASYNC, SEE_MASK_NOCLOSEPROCESS, SHELLEXECUTEINFOW,
    ShellExecuteExW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    EnumWindows, GetWindow, GetWindowLongPtrW, GetWindowTextLengthW, GetWindowThreadProcessId,
    IsWindowVisible, GWL_EXSTYLE, GW_OWNER, SW_SHOWNORMAL, WS_EX_TOOLWINDOW,
};
use windows::core::{BOOL, PCWSTR, PWSTR};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LaunchPlan {
    Shell { target: String, args: String },
    Package { aumid: String, args: String },
}

#[derive(Debug)]
pub struct LaunchOutcome {
    pub target: String,
    pub pid: u32,
    pub packaged: bool,
}

pub(crate) const APP_USER_MODEL_ID: PROPERTYKEY = PROPERTYKEY {
    fmtid: windows::core::GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
    pid: 5,
};
pub(crate) const APP_USER_MODEL_RELAUNCH_COMMAND: PROPERTYKEY = PROPERTYKEY {
    fmtid: windows::core::GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
    pid: 2,
};
pub(crate) const APP_USER_MODEL_RELAUNCH_DISPLAY_NAME: PROPERTYKEY = PROPERTYKEY {
    fmtid: windows::core::GUID::from_u128(0x9f4c2855_9f79_4b39_a8d0_e1d42de1d5f3),
    pid: 4,
};

pub(crate) fn is_packaged_app_id(id: &str) -> bool {
    id.split_once('!').is_some_and(|(family, app)| {
        family.rsplit_once('_').is_some_and(|(name, publisher)| !name.is_empty() && !publisher.is_empty())
            && !app.is_empty() && !id.contains(['\\', '/'])
    })
}

#[derive(Debug, PartialEq, Eq)]
struct PackageExecutable {
    family: String,
    relative_exe: String,
}

fn normalize_executable(path: &str) -> String {
    path.replace('/', "\\").to_ascii_lowercase()
}

fn package_executable(path: &str) -> Option<PackageExecutable> {
    let path = path.replace('/', "\\");
    let parts: Vec<_> = path.split('\\').collect();
    let apps = parts
        .iter()
        .position(|p| p.eq_ignore_ascii_case("WindowsApps"))?;
    let full_name = *parts.get(apps + 1)?;
    let identity: Vec<_> = full_name.rsplitn(5, '_').collect();
    if identity.len() != 5 || identity[0].is_empty() || identity[4].is_empty() {
        return None;
    }
    let version: Vec<_> = identity[3].split('.').collect();
    if version.len() != 4 || version.iter().any(|v| v.parse::<u16>().is_err()) {
        return None;
    }
    if !["x64", "x86", "arm", "arm64", "neutral"].contains(&identity[2]) {
        return None;
    }
    let exe = parts.get(apps + 2..)?;
    if exe.is_empty() || exe.iter().any(|p| p.is_empty() || *p == "." || *p == "..") {
        return None;
    }
    let relative_exe = normalize_executable(&exe.join("\\"));
    if !relative_exe.ends_with(".exe") {
        return None;
    }
    Some(PackageExecutable {
        family: format!("{}_{}", identity[4], identity[0]),
        relative_exe,
    })
}

fn manifest_application_ids(xml: &str, relative_exe: &str) -> Result<Vec<String>> {
    let doc = roxmltree::Document::parse(xml).context("应用清单无法解析")?;
    let mut ids = Vec::new();
    for app in doc.descendants().filter(|node| {
        node.is_element()
            && node.tag_name().name() == "Application"
            && node
                .parent()
                .is_some_and(|p| p.is_element() && p.tag_name().name() == "Applications")
    }) {
        if app
            .attribute("Executable")
            .is_some_and(|exe| normalize_executable(exe) == relative_exe)
        {
            if let Some(id) = app.attribute("Id").filter(|id| !id.is_empty()) {
                ids.push(id.to_string());
            }
        }
    }
    Ok(ids)
}

fn unique_application_id(mut ids: Vec<String>) -> Result<String> {
    ids.sort();
    ids.dedup();
    match ids.len() {
        1 => Ok(ids.remove(0)),
        0 => bail!("未找到已注册的启动入口，请从开始菜单重新添加此应用"),
        _ => bail!("此程序有多个启动入口，请从开始菜单添加对应快捷方式"),
    }
}

fn registered_package_roots(family: &str) -> Result<Vec<std::path::PathBuf>> {
    unsafe {
        let family_w = to_wide(family);
        let mut count = 0;
        let mut len = 0;
        let status =
            GetPackagesByPackageFamily(PCWSTR(family_w.as_ptr()), &mut count, None, &mut len, None);
        if status == ERROR_SUCCESS && count == 0 {
            bail!("应用已卸载或未向当前用户注册，请从开始菜单重新添加");
        }
        if status != ERROR_INSUFFICIENT_BUFFER || count > 1024 || len > 1024 * 1024 {
            bail!("查询应用注册失败（Windows {}）", status.0);
        }
        let mut names = vec![PWSTR::null(); count as usize];
        let mut buffer = vec![0u16; len as usize];
        GetPackagesByPackageFamily(
            PCWSTR(family_w.as_ptr()),
            &mut count,
            Some(names.as_mut_ptr()),
            &mut len,
            Some(PWSTR(buffer.as_mut_ptr())),
        )
        .ok()
        .context("查询应用注册失败")?;
        let mut roots = Vec::new();
        for name in names.into_iter().take(count as usize) {
            let mut path_len = 0;
            if GetPackagePathByFullName(PCWSTR(name.0), &mut path_len, None)
                != ERROR_INSUFFICIENT_BUFFER
                || path_len > 32768
            {
                continue;
            }
            let mut path = vec![0u16; path_len as usize];
            if GetPackagePathByFullName(
                PCWSTR(name.0),
                &mut path_len,
                Some(PWSTR(path.as_mut_ptr())),
            ) == ERROR_SUCCESS
            {
                roots.push(from_wide_slice(&path).into());
            }
        }
        Ok(roots)
    }
}

fn resolve_package(exe: &PackageExecutable, args: &str) -> Result<LaunchPlan> {
    let mut ids = Vec::new();
    for root in registered_package_roots(&exe.family)? {
        let path = root.join("AppxManifest.xml");
        let file = std::fs::File::open(&path).context("无法读取已注册应用的清单")?;
        if file.metadata()?.len() > 2 * 1024 * 1024 {
            bail!("应用清单过大");
        }
        let xml = std::io::read_to_string(file)?;
        ids.extend(manifest_application_ids(&xml, &exe.relative_exe)?);
    }
    let id = unique_application_id(ids)?;
    Ok(LaunchPlan::Package {
        aumid: format!("{}!{id}", exe.family),
        args: args.into(),
    })
}

/// Resolve the current registered package, even when a pin contains an old version's path.
/// Ordinary shortcuts are kept intact so ShellExecute preserves their arguments and cwd.
pub fn resolve_target(target: &str, args: &str) -> Result<LaunchPlan> {
    if target.is_empty() || target.contains('\0') || args.contains('\0') {
        bail!("启动路径或参数无效");
    }
    const APPS_FOLDER: &str = "shell:AppsFolder\\";
    if target
        .get(..APPS_FOLDER.len())
        .is_some_and(|s| s.eq_ignore_ascii_case(APPS_FOLDER))
    {
        let aumid = &target[APPS_FOLDER.len()..];
        if !aumid.contains('!') || aumid.contains(['\\', '/']) {
            bail!("应用注册入口无效");
        }
        return Ok(LaunchPlan::Package {
            aumid: aumid.into(),
            args: args.into(),
        });
    }
    if let Some(exe) = package_executable(target) {
        return resolve_package(&exe, args);
    }
    if let Some(shortcut) = crate::icons::resolve_shortcut(target) {
        if let Some(exe) = package_executable(&shortcut.target_path) {
            let combined = match (shortcut.arguments.is_empty(), args.is_empty()) {
                (true, _) => args.to_string(),
                (_, true) => shortcut.arguments,
                _ => format!("{} {args}", shortcut.arguments),
            };
            return resolve_package(&exe, &combined);
        }
    }
    Ok(LaunchPlan::Shell {
        target: target.into(),
        args: args.into(),
    })
}

fn execute(plan: LaunchPlan, monitor: Option<ScreenRect>) -> Result<LaunchOutcome> {
    unsafe {
        match plan {
            LaunchPlan::Package { aumid, args } => {
                // A local server outlives our short-lived STA launch thread.
                let manager: IApplicationActivationManager =
                    CoCreateInstance(&ApplicationActivationManager, None, CLSCTX_LOCAL_SERVER)
                        .context("无法创建 Windows 应用启动服务")?;
                let id = to_wide(&aumid);
                let parameters = to_wide(&args);
                let pid = manager
                    .ActivateApplication(PCWSTR(id.as_ptr()), PCWSTR(parameters.as_ptr()), AO_NONE)
                    .context("Windows 拒绝启动此打包应用")?;
                Ok(LaunchOutcome {
                    target: aumid,
                    pid,
                    packaged: true,
                })
            }
            LaunchPlan::Shell { target, args } => {
                let verb = to_wide("open");
                let file = to_wide(&target);
                let parameters = to_wide(&args);
                let directory = (!target.to_ascii_lowercase().ends_with(".lnk"))
                    .then(|| {
                        Path::new(&target)
                            .parent()
                            .filter(|p| p.is_dir())
                            .map(|p| to_wide(&p.to_string_lossy()))
                    })
                    .flatten();
                let mut info = SHELLEXECUTEINFOW {
                    cbSize: std::mem::size_of::<SHELLEXECUTEINFOW>() as u32,
                    // Complete shell/DDE initialization before this STA thread exits.
                    fMask: SEE_MASK_NOASYNC
                        | SEE_MASK_NOCLOSEPROCESS
                        | SEE_MASK_FLAG_NO_UI
                        | SEE_MASK_DOENVSUBST,
                    lpVerb: PCWSTR(verb.as_ptr()),
                    lpFile: PCWSTR(file.as_ptr()),
                    lpParameters: if args.is_empty() {
                        PCWSTR::null()
                    } else {
                        PCWSTR(parameters.as_ptr())
                    },
                    lpDirectory: directory
                        .as_ref()
                        .map_or(PCWSTR::null(), |p| PCWSTR(p.as_ptr())),
                    nShow: SW_SHOWNORMAL.0,
                    ..Default::default()
                };
                if let Some(monitor) = monitor.and_then(crate::windows::monitor_handle) {
                    info.fMask |= SEE_MASK_HMONITOR;
                    info.Anonymous.hMonitor = HANDLE(monitor.0);
                }
                ShellExecuteExW(&mut info).context("Windows 启动失败")?;
                let pid = if info.hProcess.is_invalid() {
                    0
                } else {
                    let pid = GetProcessId(info.hProcess);
                    let _ = CloseHandle(info.hProcess);
                    pid
                };
                Ok(LaunchOutcome {
                    target,
                    pid,
                    packaged: false,
                })
            }
        }
    }
}

/// Call on a fresh thread; synchronous completion makes native launch failures observable.
pub fn launch(target: &str, args: &str) -> Result<LaunchOutcome> {
    launch_on_monitor(target, args, None)
}

fn launch_on_monitor(target: &str, args: &str, monitor: Option<ScreenRect>) -> Result<LaunchOutcome> {
    unsafe {
        CoInitializeEx(None, COINIT_APARTMENTTHREADED | COINIT_DISABLE_OLE1DDE)
            .ok()
            .map_err(|e| anyhow!(e))
            .context("无法初始化 Windows 启动线程")?;
        let result = resolve_target(target, args).and_then(|plan| {
            let existing = monitor.map(|_| visible_launch_windows(None, &HashSet::new()));
            let outcome = execute(plan, monitor)?;
            if let (Some(rect), Some(existing)) = (monitor, existing) {
                place_new_launch_window(&outcome, rect, &existing);
            }
            Ok(outcome)
        });
        CoUninitialize();
        result
    }
}

pub fn launch_async(
    target: &str,
    args: &str,
    completed: impl FnOnce(Result<LaunchOutcome>) + Send + 'static,
) {
    let target = target.to_string();
    let args = args.to_string();
    std::thread::spawn(move || completed(launch(&target, &args)));
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum LaunchMode {
    WakeOrLaunch,
    NewInstance,
}

impl LaunchMode {
    fn try_tray(self, args: &str) -> bool {
        self == Self::WakeOrLaunch && args.is_empty()
    }
}

/// Run tray discovery and activation on the launch thread. Win11 UI Automation
/// can wait for Explorer, so it must not hold up the shared command worker.
/// Report only actual launches to the caller, just as for a normal shortcut.
pub fn launch_async_on_monitor(
    mode: LaunchMode,
    target: &str,
    args: &str,
    monitor: Option<ScreenRect>,
    completed: impl FnOnce(Result<LaunchOutcome>) + Send + 'static,
) {
    let target = target.to_string();
    let args = args.to_string();
    std::thread::spawn(move || {
        let launch = || completed(launch_on_monitor(&target, &args, monitor));
        if mode.try_tray(&args) {
            crate::traybridge::wake_or_launch(&target, launch);
        } else {
            launch();
        }
    });
}

fn visible_launch_windows(outcome: Option<&LaunchOutcome>, existing: &HashSet<isize>) -> HashSet<isize> {
    struct Scan<'a> {
        outcome: Option<&'a LaunchOutcome>,
        existing: &'a HashSet<isize>,
        windows: HashSet<isize>,
    }
    unsafe extern "system" fn collect(hwnd: HWND, data: LPARAM) -> BOOL {
        unsafe {
            let scan = &mut *(data.0 as *mut Scan<'_>);
            let id = hwnd.0 as isize;
            if scan.existing.contains(&id) || !IsWindowVisible(hwnd).as_bool()
                || GetWindow(hwnd, GW_OWNER).is_ok()
                || GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOOLWINDOW.0 != 0
                || GetWindowTextLengthW(hwnd) == 0
            {
                return BOOL(1);
            }
            if let Some(outcome) = scan.outcome {
                let mut pid = 0;
                GetWindowThreadProcessId(hwnd, Some(&mut pid));
                let matches = pid != 0 && pid == outcome.pid
                    || (outcome.packaged && crate::windows::packaged_frame_app_id(hwnd)
                        .is_some_and(|id| id.eq_ignore_ascii_case(&outcome.target)))
                    || (outcome.target.eq_ignore_ascii_case("explorer.exe")
                        && is_explorer_window(hwnd));
                if !matches {
                    return BOOL(1);
                }
            }
            scan.windows.insert(id);
            BOOL(1)
        }
    }
    let mut scan = Scan { outcome, existing, windows: HashSet::new() };
    unsafe { let _ = EnumWindows(Some(collect), LPARAM((&mut scan as *mut Scan<'_>) as isize)); }
    scan.windows
}

fn is_explorer_window(hwnd: HWND) -> bool {
    let mut class = [0_u16; 32];
    let len = unsafe { windows::Win32::UI::WindowsAndMessaging::GetClassNameW(hwnd, &mut class) };
    len > 0 && class[..len as usize].iter().copied().eq("CabinetWClass".encode_utf16())
}

fn place_new_launch_window(outcome: &LaunchOutcome, monitor: ScreenRect, existing: &HashSet<isize>) {
    if outcome.pid == 0 && !outcome.packaged && !outcome.target.eq_ignore_ascii_case("explorer.exe") {
        return;
    }
    // 只在 1.2s 内等新窗口出现：这段在后台线程上跑，但拖太久会让快照/坞状态迟到。
    let deadline = Instant::now() + Duration::from_millis(1200);
    while Instant::now() < deadline && crate::windows::monitor_handle(monitor).is_some() {
        let candidates = visible_launch_windows(Some(outcome), existing);
        // Multiple new windows can be startup dialogs. Wait for one unambiguous app window.
        if candidates.len() == 1 {
            let id = *candidates.iter().next().unwrap();
            if crate::windows::move_window_to_monitor(id, monitor) {
                return;
            }
        }
        std::thread::sleep(Duration::from_millis(120));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn explicit_launch_never_reuses_a_tray_window() {
        assert!(LaunchMode::WakeOrLaunch.try_tray(""));
        assert!(!LaunchMode::WakeOrLaunch.try_tray("--profile test"));
        assert!(!LaunchMode::NewInstance.try_tray(""));
        assert!(!LaunchMode::NewInstance.try_tray("--profile test"));
    }

    #[test]
    fn package_pin_uses_stable_identity_not_version_or_drive() {
        for version in ["1.25.3131.0", "0.0.0.1"] {
            let exe = package_executable(&format!("D:\\WindowsApps\\Microsoft.WindowsTerminal_{version}_x64__8wekyb3d8bbwe\\WindowsTerminal.exe")).unwrap();
            assert_eq!(exe.family, "Microsoft.WindowsTerminal_8wekyb3d8bbwe");
            assert_eq!(exe.relative_exe, "windowsterminal.exe");
        }
    }

    #[test]
    fn execution_alias_and_ordinary_app_are_not_installation_paths() {
        assert!(
            package_executable(r"C:\Users\me\AppData\Local\Microsoft\WindowsApps\wt.exe").is_none()
        );
        assert!(package_executable(r"C:\Tools\WindowsTerminal.exe").is_none());
        assert!(
            package_executable(r"C:\WindowsApps\App_1.0.0.0_x64__publisher\..\app.exe").is_none()
        );
    }

    #[test]
    fn namespaced_manifest_matches_exact_executable_among_multiple_apps() {
        let xml = r#"<Package xmlns="urn:test"><Applications>
          <Application Id="Wrong" Executable="helper.exe"/>
          <Application Id="App" Executable="Bin/Terminal.EXE"/>
        </Applications></Package>"#;
        assert_eq!(
            manifest_application_ids(xml, r"bin\terminal.exe").unwrap(),
            ["App"]
        );
        assert!(
            manifest_application_ids(xml, "terminal.exe")
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn ambiguous_or_missing_entries_fail_instead_of_launching_another_app() {
        assert!(unique_application_id(vec![]).is_err());
        assert!(unique_application_id(vec!["A".into(), "B".into()]).is_err());
        assert_eq!(
            unique_application_id(vec!["A".into(), "A".into()]).unwrap(),
            "A"
        );
    }

    #[test]
    fn shell_arguments_and_shortcut_paths_are_preserved() {
        let args = r#"--profile "work one" --new-window"#;
        assert_eq!(
            resolve_target(r"C:\Tools\app.exe", args).unwrap(),
            LaunchPlan::Shell {
                target: r"C:\Tools\app.exe".into(),
                args: args.into(),
            }
        );
        assert_eq!(
            resolve_target("shell:AppsFolder\\Demo_publisher!App", args).unwrap(),
            LaunchPlan::Package {
                aumid: "Demo_publisher!App".into(),
                args: args.into(),
            }
        );
    }
}
