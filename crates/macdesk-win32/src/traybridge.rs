use crate::icons::resolve_shortcut;
use crate::util::{
    friendly_app_name, from_wide_slice, hwnd_from_isize, hwnd_to_isize, to_wide,
};
use macdesk_core::state::TrayAppItem;
use std::collections::{HashMap, HashSet};
use std::path::Path;
use windows::core::{BOOL, PCWSTR, PWSTR};
use windows::Win32::Foundation::{CloseHandle, HWND, LPARAM, RECT, WPARAM};
use windows::Win32::System::Com::{CLSIDFromString, CoTaskMemFree};
use windows::Win32::System::Diagnostics::Debug::ReadProcessMemory;
use windows::Win32::System::Memory::{
    VirtualAllocEx, VirtualFreeEx, MEM_COMMIT, MEM_RELEASE, MEM_RESERVE, PAGE_READWRITE,
};
use windows::Win32::System::ProcessStatus::EnumProcesses;
use windows::Win32::System::Registry::{
    RegCloseKey, RegEnumKeyExW, RegOpenKeyExW, RegQueryValueExW, HKEY, HKEY_CURRENT_USER, KEY_READ,
    REG_BINARY, REG_DWORD, REG_SZ, REG_VALUE_TYPE,
};
use windows::Win32::System::Threading::{
    GetCurrentProcessId, OpenProcess, QueryFullProcessImageNameW, PROCESS_NAME_WIN32,
    PROCESS_QUERY_LIMITED_INFORMATION, PROCESS_VM_OPERATION, PROCESS_VM_READ, PROCESS_VM_WRITE,
};
use windows::Win32::UI::Shell::{
    SHGetKnownFolderPath, Shell_NotifyIconW, KNOWN_FOLDER_FLAG, NIF_ICON, NIF_MESSAGE, NIF_TIP,
    NIM_ADD, NIM_DELETE, NOTIFYICONDATAW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AllowSetForegroundWindow, EnumWindows, GetGUIThreadInfo, GUITHREADINFO, GUI_INMENUMODE, GUI_POPUPMENUMODE, FindWindowExW, FindWindowW, GetClassNameW,
    GetForegroundWindow, GetWindow, GetWindowLongPtrW, GetWindowRect,
    GetWindowTextLengthW, GetWindowTextW, GetWindowThreadProcessId, IsIconic, IsWindow,
    IsWindowVisible, LoadIconW, PostMessageW, SendMessageTimeoutW, SetForegroundWindow,
    GWL_EXSTYLE, GWL_STYLE, GW_OWNER, IDI_APPLICATION, SMTO_ABORTIFHUNG,
    WM_CONTEXTMENU, WM_LBUTTONDOWN, WM_LBUTTONDBLCLK,
    WM_LBUTTONUP, WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_RBUTTONUP, WS_CAPTION, WS_CHILD,
    WS_EX_NOACTIVATE, WS_EX_TOOLWINDOW, WS_EX_TRANSPARENT, WS_MINIMIZEBOX, WS_SYSMENU,
};

const TB_BUTTONCOUNT: u32 = 0x0418;
const TB_GETBUTTON: u32 = 0x0417;
const TB_GETBUTTONTEXTW: u32 = 0x044B;
const TBSTATE_HIDDEN: u8 = 0x08;
const NIS_HIDDEN: u32 = 0x0000_0001;
const NIN_SELECT: u32 = 0x0400;
const NIN_POPUPOPEN: u32 = 0x0406;
const NIN_POPUPCLOSE: u32 = 0x0407;
/// `WM_MOUSELEAVE` is not exported by the windows crate's WindowsAndMessaging module.
const WM_MOUSELEAVE_EVENT: u32 = 0x02A3;

#[repr(C, packed)]
#[derive(Default, Clone, Copy)]
struct TbButton64 {
    i_bitmap: i32,
    id_command: i32,
    fs_state: u8,
    fs_style: u8,
    b_reserved0: u16,
    b_reserved1: u32,
    dw_data: u64,
    i_string: i64,
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct TrayData64 {
    hwnd: u64,
    uid: u32,
    callback_msg: u32,
    dw_state: u32,
    u_version: u32,
    h_icon: u64,
}

fn collect_child_toolbars(parent: HWND, out: &mut Vec<HWND>) {
    let tb_cls = to_wide("ToolbarWindow32");
    let mut prev: Option<HWND> = None;
    unsafe {
        while let Ok(tb) = FindWindowExW(Some(parent), prev, PCWSTR(tb_cls.as_ptr()), PCWSTR::null()) {
            if tb.0.is_null() {
                break;
            }
            if !out.iter().any(|h| h.0 == tb.0) {
                out.push(tb);
            }
            prev = Some(tb);
        }
    }
}

fn find_tray_toolbars() -> Vec<HWND> {
    let mut out = Vec::new();
    unsafe {
        // 1. Overflow tray popup ('^') FIRST — contains user background apps (WeChat, Clash, QQ, Steam...)
        let overflow_cls = to_wide("NotifyIconOverflowWindow");
        if let Ok(ov) = FindWindowW(PCWSTR(overflow_cls.as_ptr()), PCWSTR::null()) {
            if !ov.0.is_null() {
                collect_child_toolbars(ov, &mut out);
            }
        }
        // 2. Visible & promoted taskbar notification areas (enumerate ALL ToolbarWindow32 children!)
        let tray_cls = to_wide("Shell_TrayWnd");
        if let Ok(tray) = FindWindowW(PCWSTR(tray_cls.as_ptr()), PCWSTR::null()) {
            let notify_cls = to_wide("TrayNotifyWnd");
            let pager_cls = to_wide("SysPager");
            if let Ok(notify) =
                FindWindowExW(Some(tray), None, PCWSTR(notify_cls.as_ptr()), PCWSTR::null())
            {
                if !notify.0.is_null() {
                    if let Ok(pager) =
                        FindWindowExW(Some(notify), None, PCWSTR(pager_cls.as_ptr()), PCWSTR::null())
                    {
                        if !pager.0.is_null() {
                            collect_child_toolbars(pager, &mut out);
                        }
                    }
                    collect_child_toolbars(notify, &mut out);
                }
            }
        }
    }
    out
}

fn has_win11_notify_icon_settings() -> bool {
    let subkey = to_wide("Control Panel\\NotifyIconSettings");
    unsafe {
        let mut root = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut root,
        )
        .is_ok()
        {
            let _ = RegCloseKey(root);
            true
        } else {
            false
        }
    }
}

unsafe fn safe_send(hwnd: HWND, msg: u32, w: usize, l: isize) -> usize {
    unsafe {
        let mut res = 0usize;
        if SendMessageTimeoutW(
            hwnd,
            msg,
            WPARAM(w),
            LPARAM(l),
            SMTO_ABORTIFHUNG,
            300,
            Some(&mut res),
        )
        .0 != 0
        {
            res
        } else {
            0
        }
    }
}

pub fn list_tray_items() -> Vec<TrayAppItem> {
    let mut items = Vec::new();
    let mut seen = std::collections::HashSet::new();
    let self_pid = unsafe { GetCurrentProcessId() };

    for tb in find_tray_toolbars() {
        unsafe {
            let mut explorer_pid = 0u32;
            GetWindowThreadProcessId(tb, Some(&mut explorer_pid));
            if explorer_pid == 0 {
                continue;
            }
            let Ok(hproc) = OpenProcess(
                PROCESS_VM_OPERATION | PROCESS_VM_READ | PROCESS_VM_WRITE,
                false,
                explorer_pid,
            ) else {
                continue;
            };
            let count = safe_send(tb, TB_BUTTONCOUNT, 0, 0) as isize;
            if count <= 0 || count > 256 {
                let _ = CloseHandle(hproc);
                continue;
            }
            let remote = VirtualAllocEx(hproc, None, 1024, MEM_COMMIT | MEM_RESERVE, PAGE_READWRITE);
            if remote.is_null() {
                let _ = CloseHandle(hproc);
                continue;
            }

            for idx in 0..count {
                if safe_send(tb, TB_GETBUTTON, idx as usize, remote as isize) == 0 {
                    continue;
                }
                let mut btn = TbButton64::default();
                let mut read = 0usize;
                if ReadProcessMemory(
                    hproc,
                    remote,
                    &mut btn as *mut TbButton64 as *mut _,
                    std::mem::size_of::<TbButton64>(),
                    Some(&mut read),
                )
                .is_err()
                {
                    continue;
                }
                if btn.dw_data == 0 {
                    continue;
                }
                let is_tb_hidden = (btn.fs_state & TBSTATE_HIDDEN) != 0;
                let mut td = TrayData64::default();
                if ReadProcessMemory(
                    hproc,
                    btn.dw_data as *const _,
                    &mut td as *mut TrayData64 as *mut _,
                    std::mem::size_of::<TrayData64>(),
                    Some(&mut read),
                )
                .is_err()
                {
                    continue;
                }
                // Respect app-requested NIS_HIDDEN, NOT Explorer's TBSTATE_HIDDEN (which merely marks
                // icons demoted into the overflow chevron on Win10/hybrid Win11!).
                if (td.dw_state & NIS_HIDDEN) != 0 {
                    continue;
                }
                let target_hwnd = hwnd_from_isize(td.hwnd as isize);
                if target_hwnd.0.is_null() || !IsWindow(Some(target_hwnd)).as_bool() {
                    continue;
                }
                let mut app_pid = 0u32;
                GetWindowThreadProcessId(target_hwnd, Some(&mut app_pid));
                if app_pid == 0 || app_pid == self_pid {
                    continue;
                }

                // Read tooltip text from iString pointer first, then TB_GETBUTTONTEXTW fallback
                let mut tip = String::new();
                let i_str = btn.i_string;
                if i_str > 0xFFFF {
                    let mut wbuf = vec![0u16; 220];
                    if ReadProcessMemory(
                        hproc,
                        i_str as *const _,
                        wbuf.as_mut_ptr() as *mut _,
                        wbuf.len() * 2,
                        Some(&mut read),
                    )
                    .is_ok()
                    {
                        tip = from_wide_slice(&wbuf).trim().to_string();
                    }
                }
                if tip.is_empty() {
                    let txt_len = safe_send(tb, TB_GETBUTTONTEXTW, btn.id_command as usize, remote as isize);
                    if txt_len > 0 && txt_len < 256 {
                        let mut wbuf = vec![0u16; txt_len + 1];
                        if ReadProcessMemory(
                            hproc,
                            remote,
                            wbuf.as_mut_ptr() as *mut _,
                            wbuf.len() * 2,
                            Some(&mut read),
                        )
                        .is_ok()
                        {
                            tip = from_wide_slice(&wbuf).trim().to_string();
                        }
                    }
                }

                if is_tb_hidden && td.h_icon == 0 && tip.is_empty() {
                    continue;
                }
                let exe_path = query_pid_exe(app_pid);
                if td.callback_msg == 0 && exe_path.is_empty() {
                    continue;
                }
                let exe_stem = Path::new(&exe_path)
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or("")
                    .to_ascii_lowercase();
                let is_explorer = exe_stem == "explorer";

                // Filter out redundant Windows Explorer icons (Network / Battery / Volume / Action Center)
                // that MacDesk already renders natively in MenuBar & Control Center!
                // Keep genuinely useful hardware controls (USB Safely Remove & Bluetooth)!
                let low_tip = tip.to_ascii_lowercase();
                if is_explorer {
                    let keep_hw = low_tip.contains("安全删除")
                        || low_tip.contains("弹出")
                        || low_tip.contains("safely remove")
                        || low_tip.contains("eject")
                        || low_tip.contains("蓝牙")
                        || low_tip.contains("bluetooth");
                    if !keep_hw {
                        continue;
                    }
                }

                let id = format!("{}:{}", td.hwnd, td.uid);
                if !seen.insert(id.clone()) {
                    continue;
                }

                // Clean multi-line tooltip into crisp single-line title + status subtitle
                let lines: Vec<&str> = tip
                    .lines()
                    .map(str::trim)
                    .filter(|l| !l.is_empty())
                    .collect();
                let first_line = lines.first().copied().unwrap_or("");
                let title = if is_explorer {
                    if !first_line.is_empty() {
                        first_line.to_string()
                    } else {
                        "系统设备".into()
                    }
                } else if !first_line.is_empty() && first_line.chars().count() <= 22 {
                    first_line.to_string()
                } else {
                    friendly_app_name(
                        &exe_path,
                        if first_line.is_empty() {
                            "后台应用"
                        } else {
                            first_line
                        },
                    )
                };
                let status = if lines.len() > 1 {
                    lines[1..].join(" | ")
                } else if !first_line.is_empty() && !first_line.eq_ignore_ascii_case(&title) {
                    first_line.to_string()
                } else {
                    String::new()
                };
                let full_tip = if lines.is_empty() {
                    title.clone()
                } else {
                    lines.join(" | ")
                };

                let icon_key = if td.h_icon != 0 {
                    format!("tray:{}:{:x}", id, td.h_icon)
                } else {
                    exe_path.clone()
                };

                items.push(TrayAppItem {
                    id,
                    hwnd: hwnd_to_isize(target_hwnd),
                    uid: td.uid,
                    callback_msg: td.callback_msg,
                    u_version: if td.u_version == 4 { 4 } else { 0 },
                    pid: app_pid,
                    h_icon: td.h_icon as isize,
                    title,
                    status,
                    tooltip: full_tip,
                    exe_path,
                    icon_key,
                    is_system: is_explorer,
                });
            }

            let _ = VirtualFreeEx(hproc, remote, 0, MEM_RELEASE);
            let _ = CloseHandle(hproc);
        }
    }

    // Windows 11 22H2 / 23H2 / 24H2 moved overflow icons to XAML (`TopLevelWindowForOverflowXamlIsland`)
    // and `HKCU\Control Panel\NotifyIconSettings`. Even on hybrid Win11 setups where a legacy
    // `ToolbarWindow32` still reports 1-2 promoted icons, we MUST merge Win11 `NotifyIconSettings`
    // discoveries so hidden overflow tray icons are NEVER missing!
    if items.is_empty() || has_win11_notify_icon_settings() {
        let win11_items = discover_win11_tray_items(self_pid);
        if items.is_empty() {
            items = win11_items;
        } else {
            let mut existing_exes: HashSet<String> = items
                .iter()
                .filter(|it| !it.exe_path.is_empty())
                .map(|it| it.exe_path.to_ascii_lowercase())
                .collect();
            let mut existing_pins: HashSet<String> =
                items.iter().map(|it| it.pin_key()).collect();
            for it in win11_items {
                let low = it.exe_path.to_ascii_lowercase();
                let pk = it.pin_key();
                if (!low.is_empty() && existing_exes.contains(&low)) || existing_pins.contains(&pk) {
                    continue;
                }
                if !low.is_empty() {
                    existing_exes.insert(low);
                }
                existing_pins.insert(pk);
                items.push(it);
            }
        }
    }

    // Optional explorer hook: enrich registry-discovered icons with real callback messages.
    crate::trayhook::apply_to_items(&mut items);

    // Third-party apps FIRST, useful Windows hardware items (Bluetooth / USB Eject) at the end
    items.sort_by_key(|it| it.is_system);
    items
}

/// Expands Windows 11 `NotifyIconSettings` KnownFolder GUID prefixes (e.g.
/// `{6D809377-6AF0-444B-8957-A3773F02200E}\Tencent\Weixin\Weixin.exe`) into real filesystem paths.
/// Calls native Win32 `SHGetKnownFolderPath` first so EVERY Windows KnownFolder GUID resolves accurately,
/// with a static environment-variable fallback table.
pub(crate) fn expand_known_folder_guid(raw: &str) -> String {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return trimmed.to_string();
    }
    let Some(end) = trimmed.find('}') else {
        return trimmed.to_string();
    };
    let guid_str = &trimmed[..=end];
    let guid = guid_str.to_ascii_uppercase();
    let rest = &trimmed[end + 1..];

    // 1. Native Win32 SHGetKnownFolderPath handles ALL registered KnownFolder GUIDs
    let wguid = to_wide(guid_str);
    let native_base = unsafe {
        CLSIDFromString(PCWSTR(wguid.as_ptr())).ok().and_then(|rfid| {
            SHGetKnownFolderPath(&rfid, KNOWN_FOLDER_FLAG(0), None)
                .ok()
                .and_then(|pwstr| {
                    let s = pwstr.to_string().ok();
                    CoTaskMemFree(Some(pwstr.0 as *const _));
                    s.filter(|p| !p.is_empty())
                })
        })
    };

    let base: Option<String> = native_base.or_else(|| match guid.as_str() {
        // FOLDERID_ProgramFiles
        "{905E63B6-C1BF-494E-B29C-65B732D3D21A}" | "{6D809377-6AF0-444B-8957-A3773F02200E}" => {
            std::env::var("ProgramFiles").ok().or_else(|| Some("C:\\Program Files".into()))
        }
        // FOLDERID_ProgramFilesX86
        "{7C5A40EF-A0FB-4BFC-874A-C0F2E0B9FA8E}" => {
            std::env::var("ProgramFiles(x86)")
                .ok()
                .or_else(|| Some("C:\\Program Files (x86)".into()))
        }
        // FOLDERID_System / SystemX86
        "{1AC14E77-02E7-4E5D-B744-2EB1AE5198B7}" => std::env::var("SystemRoot")
            .ok()
            .map(|r| format!("{r}\\System32"))
            .or_else(|| Some("C:\\Windows\\System32".into())),
        "{D65231B0-B2F1-4857-A4CE-A8E7C6EA7D27}" => std::env::var("SystemRoot")
            .ok()
            .map(|r| format!("{r}\\SysWOW64"))
            .or_else(|| Some("C:\\Windows\\SysWOW64".into())),
        // FOLDERID_Windows
        "{F38BF404-1D43-42F2-9305-67DE0B28FC23}" => {
            std::env::var("SystemRoot").ok().or_else(|| Some("C:\\Windows".into()))
        }
        // FOLDERID_LocalAppData
        "{F1B32785-6FBA-4FCF-9D55-7B8E7F157091}" => std::env::var("LOCALAPPDATA").ok(),
        // FOLDERID_RoamingAppData
        "{3EB685DB-65F9-4CF6-A03A-E3EF65729F3D}" => std::env::var("APPDATA").ok(),
        // FOLDERID_Profile
        "{5E6C858F-0E22-4760-9AFE-EA3317B67173}" => std::env::var("USERPROFILE").ok(),
        // FOLDERID_Desktop
        "{B4BFCC3A-DB2C-424C-B029-7FE99A87C641}" => {
            dirs::desktop_dir().map(|p| p.to_string_lossy().to_string())
        }
        // FOLDERID_ProgramData
        "{62AB5D82-FDC1-4DC3-A9DD-070D1D495D97}" => std::env::var("ProgramData").ok(),
        _ => None,
    });
    if let Some(prefix) = base {
        format!("{}{}", prefix.trim_end_matches('\\'), rest)
    } else {
        trimmed.to_string()
    }
}

fn is_win11_system_shell_noise(stem: &str) -> bool {
    matches!(
        stem,
        "" | "explorer"
            | "sihost"
            | "shellexperiencehost"
            | "startmenuexperiencehost"
            | "searchhost"
            | "searchapp"
            | "textinputhost"
            | "ctfmon"
            | "runtimebroker"
            | "svchost"
            | "dwm"
            | "csrss"
            | "conhost"
            | "applicationframehost"
            | "systemsettings"
            | "lockapp"
            | "widgets"
            | "widgetservice"
            | "phoneexperiencehost"
            | "macdesk"
            | "macdesk-guard"
    )
}

unsafe fn reg_read_string(hkey: HKEY, name: &str) -> Option<String> {
    let wname = to_wide(name);
    let mut ty = REG_VALUE_TYPE(0);
    let mut size = 0u32;
    let ok = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            None,
            Some(&mut size),
        )
        .is_ok()
    };
    if !ok || ty != REG_SZ || size < 2 || size > 4096 {
        return None;
    }
    let mut buf = vec![0u16; (size as usize / 2) + 1];
    let ok2 = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            Some(buf.as_mut_ptr() as *mut u8),
            Some(&mut size),
        )
        .is_ok()
    };
    if !ok2 {
        return None;
    }
    let s = from_wide_slice(&buf).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

unsafe fn reg_read_u32(hkey: HKEY, name: &str) -> Option<u32> {
    let wname = to_wide(name);
    let mut ty = REG_VALUE_TYPE(0);
    let mut data = 0u32;
    let mut size = std::mem::size_of::<u32>() as u32;
    let ok = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            Some(&mut data as *mut u32 as *mut u8),
            Some(&mut size),
        )
        .is_ok()
    };
    if ok && ty == REG_DWORD {
        Some(data)
    } else {
        None
    }
}

unsafe fn reg_has_nonempty_binary(hkey: HKEY, name: &str) -> bool {
    let wname = to_wide(name);
    let mut ty = REG_VALUE_TYPE(0);
    let mut size = 0u32;
    let ok = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wname.as_ptr()),
            None,
            Some(&mut ty),
            None,
            Some(&mut size),
        )
        .is_ok()
    };
    ok && ty == REG_BINARY && size >= 16 && size <= 512 * 1024
}

/// Reads Win11's native cached `IconSnapshot` binary blob from
/// `HKCU\Control Panel\NotifyIconSettings\<subkey>` so tray icons match native Explorer faithfully!
pub fn read_win11_notify_icon_snapshot(subkey: &str) -> Option<Vec<u8>> {
    if subkey.is_empty() || subkey.contains('\\') || subkey.contains('/') {
        return None;
    }
    let full_key = to_wide(&format!("Control Panel\\NotifyIconSettings\\{subkey}"));
    let val_name = to_wide("IconSnapshot");
    unsafe {
        let mut hkey = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(full_key.as_ptr()),
            Some(0),
            KEY_READ,
            &mut hkey,
        )
        .is_err()
        {
            return None;
        }
        let mut ty = REG_VALUE_TYPE(0);
        let mut size = 0u32;
        let ok = RegQueryValueExW(
            hkey,
            PCWSTR(val_name.as_ptr()),
            None,
            Some(&mut ty),
            None,
            Some(&mut size),
        )
        .is_ok();
        let res = if ok && ty == REG_BINARY && size >= 16 && size <= 512 * 1024 {
            let mut buf = vec![0u8; size as usize];
            if RegQueryValueExW(
                hkey,
                PCWSTR(val_name.as_ptr()),
                None,
                Some(&mut ty),
                Some(buf.as_mut_ptr()),
                Some(&mut size),
            )
            .is_ok()
            {
                buf.truncate(size as usize);
                Some(buf)
            } else {
                None
            }
        } else {
            None
        };
        let _ = RegCloseKey(hkey);
        res
    }
}

fn discover_win11_tray_items(self_pid: u32) -> Vec<TrayAppItem> {
    // 1. Snapshot all live running processes
    let mut pids = vec![0u32; 2048];
    let mut bytes_returned = 0u32;
    let ok = unsafe {
        EnumProcesses(
            pids.as_mut_ptr(),
            (pids.len() * std::mem::size_of::<u32>()) as u32,
            &mut bytes_returned,
        )
        .is_ok()
    };
    if !ok {
        return Vec::new();
    }
    let count = (bytes_returned as usize) / std::mem::size_of::<u32>();
    let mut running_by_path: HashMap<String, (u32, String)> = HashMap::new();
    let mut running_by_stem: HashMap<String, (u32, String)> = HashMap::new();
    for &pid in &pids[..count.min(pids.len())] {
        if pid == 0 || pid == self_pid {
            continue;
        }
        let exe = query_pid_exe(pid);
        if exe.is_empty() {
            continue;
        }
        let stem = exe_stem_lower(&exe);
        if is_win11_system_shell_noise(&stem) || is_helper_subprocess_stem(&stem) {
            continue;
        }
        let low = exe.to_ascii_lowercase();
        running_by_path.entry(low).or_insert((pid, exe.clone()));
        let norm = normalize_wake_app_stem(&stem).to_string();
        running_by_stem.entry(norm).or_insert((pid, exe));
    }

    // 2. Scan top-level windows to know which exes have hidden tray-resident main windows vs visible windows
    struct WinCtx {
        self_pid: u32,
        pid_exe_cache: HashMap<u32, String>,
        visible_exes: HashSet<String>,
        hidden_main_by_exe: HashMap<String, (u32, isize, String, String, i32)>,
    }
    unsafe extern "system" fn scan_cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lp.0 as *mut WinCtx);
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 || pid == ctx.self_pid {
                return BOOL(1);
            }
            let score = score_restorable_window(hwnd);
            if score <= 0 {
                return BOOL(1);
            }
            let exe = ctx
                .pid_exe_cache
                .entry(pid)
                .or_insert_with(|| query_pid_exe(pid))
                .clone();
            if exe.is_empty() {
                return BOOL(1);
            }
            let low = exe.to_ascii_lowercase();
            if IsWindowVisible(hwnd).as_bool() {
                ctx.visible_exes.insert(low);
            } else {
                let title = window_title_string(hwnd);
                let replace = ctx
                    .hidden_main_by_exe
                    .get(&low)
                    .is_none_or(|prev| score > prev.4);
                if replace {
                    ctx.hidden_main_by_exe
                        .insert(low, (pid, hwnd_to_isize(hwnd), exe, title, score));
                }
            }
            BOOL(1)
        }
    }
    let mut wctx = WinCtx {
        self_pid,
        pid_exe_cache: HashMap::new(),
        visible_exes: HashSet::new(),
        hidden_main_by_exe: HashMap::new(),
    };
    unsafe {
        let _ = EnumWindows(Some(scan_cb), LPARAM(&mut wctx as *mut WinCtx as isize));
    }

    let mut items = Vec::new();
    let mut seen_exes: HashSet<String> = HashSet::new();

    // 3. Read Win11 `HKCU\Control Panel\NotifyIconSettings` intersected with live running processes.
    //    Score all matching registry subkeys per exe so newer entries with `IconSnapshot` / `InitialTooltip`
    //    ALWAYS win over stale older version entries, and hidden overflow icons (`IsPromoted == 0` or absent)
    //    are reliably discovered even when versioned app subfolders change paths!
    let mut best_by_exe: HashMap<String, (i32, TrayAppItem)> = HashMap::new();
    unsafe {
        let subkey = to_wide("Control Panel\\NotifyIconSettings");
        let mut root = HKEY::default();
        if RegOpenKeyExW(
            HKEY_CURRENT_USER,
            PCWSTR(subkey.as_ptr()),
            Some(0),
            KEY_READ,
            &mut root,
        )
        .is_ok()
        {
            let mut idx = 0u32;
            loop {
                let mut name_buf = [0u16; 128];
                let mut name_len = name_buf.len() as u32;
                if RegEnumKeyExW(
                    root,
                    idx,
                    Some(PWSTR(name_buf.as_mut_ptr())),
                    &mut name_len,
                    None,
                    None,
                    None,
                    None,
                )
                .is_err()
                {
                    break;
                }
                idx += 1;

                let mut child = HKEY::default();
                if RegOpenKeyExW(
                    root,
                    PCWSTR(name_buf.as_ptr()),
                    Some(0),
                    KEY_READ,
                    &mut child,
                )
                .is_err()
                {
                    continue;
                }

                let subkey_name = from_wide_slice(&name_buf[..name_len as usize]);
                let raw_exe = reg_read_string(child, "ExecutablePath").unwrap_or_default();
                let tip = reg_read_string(child, "InitialTooltip").unwrap_or_default();
                let is_promoted = reg_read_u32(child, "IsPromoted").unwrap_or(0);
                let uid_opt = reg_read_u32(child, "UID");
                let uid = uid_opt.unwrap_or(idx);
                let has_snapshot = reg_has_nonempty_binary(child, "IconSnapshot");
                let _ = RegCloseKey(child);

                if raw_exe.is_empty() {
                    continue;
                }
                let expanded = expand_known_folder_guid(&raw_exe);
                let exp_low = expanded.to_ascii_lowercase();
                let stem = exe_stem_lower(&expanded);
                if is_win11_system_shell_noise(&stem) || is_helper_subprocess_stem(&stem) {
                    continue;
                }
                let norm = normalize_wake_app_stem(&stem);

                // Match exact expanded path first, then normalized stem fallback when the registry entry
                // carries real tray metadata (`InitialTooltip`, `IconSnapshot`, or `IsPromoted == 1`) so
                // updated version-subfolder apps (WeChat/Discord/Electron/Quark) and hidden overflow apps match!
                let (exact_match, matched) = if let Some(m) = running_by_path.get(&exp_low) {
                    (true, Some(m.clone()))
                } else if !tip.is_empty() || has_snapshot || is_promoted == 1 {
                    (false, running_by_stem.get(norm).cloned())
                } else {
                    (false, None)
                };
                let Some((run_pid, real_exe)) = matched else {
                    continue;
                };
                let real_low = real_exe.to_ascii_lowercase();

                let mut score = if exact_match { 1000 } else { 400 };
                if has_snapshot {
                    score += 220;
                }
                if !tip.is_empty() {
                    score += 120;
                }
                if is_promoted == 1 {
                    score += 40;
                }
                if uid_opt.is_some() {
                    score += 15;
                }
                if best_by_exe
                    .get(&real_low)
                    .is_some_and(|(prev_score, _)| *prev_score >= score)
                {
                    continue;
                }

                let hidden_info = wctx.hidden_main_by_exe.get(&real_low);
                let best_pid = hidden_info.map(|h| h.0).unwrap_or(run_pid);
                let best_hwnd = hidden_info.map(|h| h.1).unwrap_or(0);
                let is_hidden_tray = hidden_info.is_some() && !wctx.visible_exes.contains(&real_low);

                let first_line = tip
                    .lines()
                    .map(str::trim)
                    .find(|l| !l.is_empty())
                    .unwrap_or("");
                // Preserve native Win11 tray tooltip name faithfully (up to 36 chars)
                let title = if !first_line.is_empty() && first_line.chars().count() <= 36 {
                    first_line.to_string()
                } else {
                    friendly_app_name(&real_exe, first_line)
                };
                let status = if is_hidden_tray {
                    "已隐藏到托盘".to_string()
                } else if is_promoted == 1 {
                    "系统置顶".to_string()
                } else {
                    "隐藏托盘".to_string()
                };
                let is_system = exe_stem_lower(&real_exe) == "securityhealthsystray";
                let icon_key = if has_snapshot && !subkey_name.is_empty() {
                    format!("win11-snap:{subkey_name}")
                } else {
                    real_exe.clone()
                };

                best_by_exe.insert(
                    real_low.clone(),
                    (
                        score,
                        TrayAppItem {
                            id: format!("win11:{real_low}"),
                            hwnd: best_hwnd,
                            uid,
                            callback_msg: 0,
                            u_version: 0,
                            pid: best_pid,
                            h_icon: 0,
                            title: title.clone(),
                            status: status.clone(),
                            tooltip: if tip.is_empty() { title } else { tip },
                            exe_path: real_exe,
                            icon_key,
                            is_system,
                        },
                    ),
                );
            }
            let _ = RegCloseKey(root);
        }
    }
    for (real_low, (_, item)) in best_by_exe {
        seen_exes.insert(real_low);
        items.push(item);
    }

    // 4. Fallback: also surface any running single-instance app that currently has a hidden
    //    tray-resident main window (catches portable apps not yet listed in NotifyIconSettings)
    for (exe_low, (pid, hwnd, exe_path, win_title, _)) in wctx.hidden_main_by_exe {
        if wctx.visible_exes.contains(&exe_low) || seen_exes.contains(&exe_low) {
            continue;
        }
        let stem = exe_stem_lower(&exe_path);
        let norm = normalize_wake_app_stem(&stem);
        if is_win11_system_shell_noise(&stem)
            || is_helper_subprocess_stem(&stem)
            || is_multi_window_launch_app(norm)
        {
            continue;
        }
        seen_exes.insert(exe_low.clone());
        let title = friendly_app_name(&exe_path, &win_title);
        items.push(TrayAppItem {
            id: format!("win11-hid:{exe_low}"),
            hwnd,
            uid: pid,
            callback_msg: 0,
            u_version: 0,
            pid,
            h_icon: 0,
            title: title.clone(),
            status: "已隐藏到托盘".into(),
            tooltip: if win_title.is_empty() { title } else { win_title },
            exe_path: exe_path.clone(),
            icon_key: exe_path,
            is_system: false,
        });
    }

    items.sort_by(|a, b| a.is_system.cmp(&b.is_system).then_with(|| a.title.cmp(&b.title)));
    items
}

pub(crate) fn query_pid_exe(pid: u32) -> String {
    unsafe {
        let Ok(h) = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid) else {
            return String::new();
        };
        let mut buf = [0u16; 512];
        let mut len = buf.len() as u32;
        let ok = QueryFullProcessImageNameW(h, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len)
            .is_ok();
        let _ = CloseHandle(h);
        if ok {
            String::from_utf16_lossy(&buf[..len as usize])
        } else {
            String::new()
        }
    }
}

fn make_word_pair(lo: i32, hi: i32) -> usize {
    (((hi as u16) as usize) << 16) | ((lo as u16) as usize)
}

fn exe_stem_lower(path: &str) -> String {
    Path::new(path)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .to_ascii_lowercase()
}

/// Normalizes common Chinese/desktop app launcher & main-process aliases so e.g.
/// `WeChat.exe` and WeChat 4.0's `Weixin.exe`, or `QQScLauncher.exe` and `QQ.exe`,
/// cleanly recognize the same running instance.
pub(crate) fn normalize_wake_app_stem(stem: &str) -> &str {
    match stem {
        "wechat" | "weixin" => "wechat",
        "qq" | "qqnt" | "qqsclauncher" => "qq",
        "dingtalk" | "dingtalklauncher" => "dingtalk",
        "feishu" | "lark" => "feishu",
        other => other,
    }
}

fn is_helper_subprocess_stem(stem: &str) -> bool {
    matches!(
        stem,
        "wechatappex"
            | "wechatbrowser"
            | "wechatplayer"
            | "wechatupdate"
            | "wechatocr"
            | "weixinappex"
            | "qqprotect"
            | "qqexternal"
            | "steamwebhelper"
            | "crashpad_handler"
            | "crashreporter"
            | "updater"
            | "update"
            | "uninst"
            | "uninstall"
    )
}

/// Multi-window apps (browsers, terminals, Explorer, editors) should open fresh windows
/// when explicitly launched instead of hijacking a background/tray helper process.
pub(crate) fn is_multi_window_launch_app(norm_stem: &str) -> bool {
    matches!(
        norm_stem,
        "" | "explorer"
            | "chrome"
            | "msedge"
            | "firefox"
            | "brave"
            | "arc"
            | "vivaldi"
            | "opera"
            | "wt"
            | "windowsterminal"
            | "cmd"
            | "powershell"
            | "pwsh"
            | "notepad"
            | "code"
            | "cursor"
            | "windsurf"
            | "antigravity"
    )
}

pub(crate) fn wake_exe_matches(
    candidate_exe: &str,
    target_exe_low: &str,
    target_norm: &str,
) -> bool {
    if candidate_exe.is_empty() {
        return false;
    }
    let cand_low = candidate_exe.to_ascii_lowercase();
    if !target_exe_low.is_empty() && cand_low == target_exe_low {
        return true;
    }
    let cand_stem = exe_stem_lower(candidate_exe);
    if cand_stem.is_empty() || is_helper_subprocess_stem(&cand_stem) {
        return false;
    }
    !target_norm.is_empty() && normalize_wake_app_stem(&cand_stem) == target_norm
}

unsafe fn window_class_string(hwnd: HWND) -> String {
    let mut buf = [0u16; 128];
    let n = unsafe { GetClassNameW(hwnd, &mut buf) };
    if n > 0 {
        String::from_utf16_lossy(&buf[..n as usize])
    } else {
        String::new()
    }
}

unsafe fn window_title_string(hwnd: HWND) -> String {
    let len = unsafe { GetWindowTextLengthW(hwnd) };
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; (len as usize).min(256) + 1];
    let n = unsafe { GetWindowTextW(hwnd, &mut buf) };
    if n > 0 {
        String::from_utf16_lossy(&buf[..n as usize]).trim().to_string()
    } else {
        String::new()
    }
}

/// Scores a top-level HWND as a restorable main window for an app hidden/minimized to tray.
/// Supports BOTH classic `WS_CAPTION` windows AND frameless custom-chrome apps (WeChat 3.9/4.0,
/// QQ/QQNT, DingTalk, Feishu, NetEase CloudMusic, Clash, Telegram, Steam) while strictly
/// rejecting tiny/0x0 message-only, IME, shadow, tooltip, and child helper windows!
unsafe fn score_restorable_window(hwnd: HWND) -> i32 {
    unsafe {
        let st = GetWindowLongPtrW(hwnd, GWL_STYLE) as u32;
        if (st & WS_CHILD.0) != 0 {
            return 0;
        }
        let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
        if (ex & (WS_EX_TOOLWINDOW.0 | WS_EX_NOACTIVATE.0 | WS_EX_TRANSPARENT.0)) != 0 {
            return 0;
        }
        if let Ok(owner) = GetWindow(hwnd, GW_OWNER) {
            if !owner.0.is_null() {
                return 0;
            }
        }

        let cls = window_class_string(hwnd);
        let cls_low = cls.to_ascii_lowercase();
        if cls_low.is_empty()
            || matches!(
                cls.as_str(),
                "IME"
                    | "MSCTFIME UI"
                    | "GDI+ Hook Window Class"
                    | "OleMainThreadWndClass"
                    | "CicMarshalWndClass"
                    | "tooltips_class32"
                    | "Chrome_WidgetWin_0"
                    | "Chrome_WidgetWin_2"
                    | "Chrome_SystemMessageWindow"
                    | "Static"
                    | "Button"
                    | "ComboLBox"
            )
            || cls_low.contains("toolsavebits")
            || cls_low.contains("popupdropshadow")
            || cls_low.contains("dropshadow")
            || cls_low.contains("shadow")
            || cls_low.contains("tooltip")
            || cls_low.contains("trayicon")
            || cls_low.contains("messageonly")
        {
            return 0;
        }

        let title = window_title_string(hwnd);
        let title_low = title.to_ascii_lowercase();
        if matches!(
            title.as_str(),
            "Default IME" | "MSCTFIME UI" | "GDI+ Window" | "Program Manager"
        ) || title_low.starts_with("__wails_hidden")
            || title_low.contains("wails_hidden")
        {
            return 0;
        }

        let is_known_main_cls = matches!(
            cls.as_str(),
            "WeChatMainWndForPC"
                | "WeChatLoginWndForPC"
                | "TXGuiFoundation"
                | "OrpheusBrowserHost"
                | "StandardFrame_DingTalk"
                | "Chrome_WidgetWin_1"
                | "mmui::MainWindow"
                | "SDL_app"
                | "vguiPopupWindow"
        ) || cls.ends_with("QWindowIcon")
            || cls.ends_with("QWindowOwnDCIcon");

        let has_title = !title.is_empty();
        let has_cap = (st & WS_CAPTION.0) == WS_CAPTION.0;
        let has_sysmenu = (st & WS_SYSMENU.0) != 0;
        let has_minbox = (st & WS_MINIMIZEBOX.0) != 0;
        if !has_title && !is_known_main_cls {
            return 0;
        }

        let visible = IsWindowVisible(hwnd).as_bool();
        let iconic = IsIconic(hwnd).as_bool();
        if !visible && !iconic && !crate::windows::hidden_main_window_is_safe(&cls, &title) {
            return 0;
        }
        // CRITICAL for Win11 Tray Wake: NEVER forcibly `SW_SHOW` an unknown hidden frameless
        // internal helper/popup window that lacks WS_CAPTION + WS_SYSMENU (causes broken small
        // windows without Minimize/Maximize/Close buttons!). Let `shell_open` re-open the app's
        // real main window cleanly instead!
        if !visible && !iconic && !is_known_main_cls && !(has_cap && has_sysmenu) {
            return 0;
        }
        let mut rc = RECT::default();
        let (rw, rh) = if GetWindowRect(hwnd, &mut rc).is_ok() {
            ((rc.right - rc.left).max(0), (rc.bottom - rc.top).max(0))
        } else {
            (0, 0)
        };

        // Never wake a 0x0 or tiny hidden message/helper window (prevents ghost blank boxes!)
        let large_enough = rw >= 260 && rh >= 180;
        if !visible && !iconic && !large_enough {
            return 0;
        }
        if visible && !iconic && (rw < 80 || rh < 60) {
            return 0;
        }

        let mut score = 100;
        if visible {
            score += 10_000;
        }
        if is_known_main_cls {
            score += 3_000;
        }
        if has_cap && has_sysmenu && has_minbox {
            score += 1_400;
        } else if has_cap && has_sysmenu {
            score += 600;
        }
        if has_title {
            score += 800;
        }
        if iconic {
            score += 200;
        }
        let area_bonus = ((rw as i64 * rh as i64).min(2_000_000) / 2_000) as i32;
        score + area_bonus
    }
}

unsafe fn activate_restored_window(hwnd: HWND, pid: u32) {
    unsafe {
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        // The launch worker owns no windows and can wait for other background activations.
        crate::windows::focus_window_serial(hwnd_to_isize(hwnd));
    }
}

fn try_restore_pid_window(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    struct Ctx {
        pid: u32,
        best_hwnd: HWND,
        best_score: i32,
    }
    unsafe extern "system" fn enum_cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lp.0 as *mut Ctx);
            let mut p = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut p));
            if p != ctx.pid {
                return BOOL(1);
            }
            let score = score_restorable_window(hwnd);
            if score > ctx.best_score {
                ctx.best_score = score;
                ctx.best_hwnd = hwnd;
            }
            BOOL(1)
        }
    }
    let mut ctx = Ctx {
        pid,
        best_hwnd: HWND::default(),
        best_score: 0,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut Ctx as isize));
        if ctx.best_hwnd.0.is_null() {
            return false;
        }
        activate_restored_window(ctx.best_hwnd, pid);
        true
    }
}

fn try_restore_matching_exe_window(
    target_exe_low: &str,
    target_norm: &str,
    visible_only: bool,
) -> bool {
    struct Ctx<'a> {
        target_exe_low: &'a str,
        target_norm: &'a str,
        visible_only: bool,
        pid_exe_cache: HashMap<u32, String>,
        best_hwnd: HWND,
        best_pid: u32,
        best_score: i32,
    }
    unsafe extern "system" fn enum_cb(hwnd: HWND, lp: LPARAM) -> BOOL {
        unsafe {
            let ctx = &mut *(lp.0 as *mut Ctx<'_>);
            if ctx.visible_only && !IsWindowVisible(hwnd).as_bool() {
                return BOOL(1);
            }
            let mut pid = 0u32;
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
            if pid == 0 {
                return BOOL(1);
            }
            let exe = ctx
                .pid_exe_cache
                .entry(pid)
                .or_insert_with(|| query_pid_exe(pid));
            if !wake_exe_matches(exe, ctx.target_exe_low, ctx.target_norm)
                || (ctx.visible_only
                    && !crate::windows::is_live_app_window(hwnd_to_isize(hwnd), pid))
            {
                return BOOL(1);
            }
            let score = score_restorable_window(hwnd);
            if score > ctx.best_score {
                ctx.best_score = score;
                ctx.best_hwnd = hwnd;
                ctx.best_pid = pid;
            }
            BOOL(1)
        }
    }
    let mut ctx = Ctx {
        target_exe_low,
        target_norm,
        visible_only,
        pid_exe_cache: HashMap::new(),
        best_hwnd: HWND::default(),
        best_pid: 0,
        best_score: 0,
    };
    unsafe {
        let _ = EnumWindows(Some(enum_cb), LPARAM(&mut ctx as *mut Ctx<'_> as isize));
        if ctx.best_hwnd.0.is_null() {
            return false;
        }
        if visible_only {
            // A denied foreground request is still handled. Only a stale window
            // should fall through to the client's own activation entry.
            return crate::windows::focus_live_app_window(
                hwnd_to_isize(ctx.best_hwnd),
                ctx.best_pid,
                None,
            )
            .is_some();
        }
        activate_restored_window(ctx.best_hwnd, ctx.best_pid);
        true
    }
}

// Only one worker may send a tray gesture or launch fallback for a given chat client.
// Do not hold the set lock while waiting on Explorer or a foreground handoff.
fn with_chat_wake(group: &'static str, wake: impl FnOnce()) {
    static ACTIVE: std::sync::LazyLock<parking_lot::Mutex<HashSet<&'static str>>> =
        std::sync::LazyLock::new(Default::default);
    struct Pending(&'static str);
    impl Drop for Pending {
        fn drop(&mut self) {
            ACTIVE.lock().remove(self.0);
        }
    }
    if ACTIVE.lock().insert(group) {
        let _pending = Pending(group);
        wake();
    }
}

// A chat client may suspend its input controller while hiding via its own hotkey.
// Keep discovery of hidden windows for tray icons, but let the client show its UI.
fn try_wake_chat_app(
    target_exe_low: &str,
    target_norm: &str,
    load_tray: impl FnOnce() -> Vec<TrayAppItem>,
) -> bool {
    if try_restore_matching_exe_window(target_exe_low, target_norm, true) {
        return true;
    }
    // Win11 may only expose an XAML icon. Once a click is sent, the client owns
    // the transition even if its window does not take focus immediately. If the
    // icon is unavailable, false delegates to the original shortcut or executable.
    load_tray()
        .iter()
        .find(|item| {
            !item.is_system && wake_exe_matches(&item.exe_path, target_exe_low, target_norm)
        })
        .is_some_and(|item| {
            // An in-flight UI Automation request can still deliver its click after a timeout.
            send_tray_click(item, false, false, crate::windows::get_cursor_pos()).unwrap_or(true)
        })
}

/// Smartly wakes an already-running tray / background-resident app (WeChat / Weixin / QQ /
/// DingTalk / Feishu / Steam / Clash / NetEase CloudMusic / etc.) when clicked from the Dock
/// or Launchpad, instead of spawning a duplicate process or second login window!
///
/// Call only on a worker that owns no windows. Restoring a tray window may
/// wait for a foreground handoff that needs the UI thread to pump messages.
///
/// Strategy:
/// 1. Resolve `.lnk` shortcut to the real target `.exe` (with WeChat/Weixin & QQ/QQNT alias normalization).
/// 2. Skip multi-window apps (browsers, terminals, Explorer, code editors) so they still launch fresh windows.
/// 3. Let chat clients handle hidden windows through their own tray or launch entry.
/// 4. Keep legacy tray and main-window restoration for other resident applications.
pub(crate) fn wake_or_launch(path: &str, launch: impl FnOnce()) {
    let shortcut = resolve_shortcut(path);
    // Launch arguments may request a specific document/profile or a new window.
    if shortcut.as_ref().is_some_and(|r| !r.arguments.is_empty()) {
        return launch();
    }
    let resolved = shortcut
        .filter(|r| !r.target_path.is_empty())
        .map(|r| r.target_path)
        .unwrap_or_else(|| path.to_string());
    let target_exe_low = resolved.trim().to_ascii_lowercase();
    let stem = exe_stem_lower(&resolved);
    let target_norm = normalize_wake_app_stem(&stem);

    if is_multi_window_launch_app(target_norm) {
        launch();
    } else if let Some(group) = crate::windows::tray_chat_group_for_exe_path(target_norm) {
        with_chat_wake(group, || {
            if !try_wake_chat_app(&target_exe_low, target_norm, list_tray_items) {
                launch();
            }
        });
    } else if !try_wake_other_app(&target_exe_low, target_norm) {
        launch();
    }
}

fn try_wake_other_app(target_exe_low: &str, target_norm: &str) -> bool {
    // Pass 1: Native Win10 / classic ToolbarWindow32 tray icon click ONLY when legacy toolbars
    // exist! Skips the expensive 2048-PID EnumProcesses + Win11 NotifyIconSettings registry scan
    // on every Dock app click on Windows 11 22H2/23H2/24H2!
    if !find_tray_toolbars().is_empty() {
        let tray_items = list_tray_items();
        if let Some(item) = tray_items
            .iter()
            .find(|it| !it.is_system && wake_exe_matches(&it.exe_path, target_exe_low, target_norm))
        {
            let sent = click_tray_item(item, false);
            if sent {
                // Dock activation may additionally restore an app's main window. Native tray
                // clicks must never use foreground ownership as evidence that a click failed:
                // screenshot tools and background utilities intentionally don't take focus.
                std::thread::sleep(std::time::Duration::from_millis(75));
                if !is_pid_foreground(item.pid) && !try_restore_pid_window(item.pid) {
                    let _ = try_restore_matching_exe_window(target_exe_low, target_norm, false);
                }
                return true;
            }
        }
    }

    // Pass 2: Fast EnumWindows wake for Win11 XAML overflow tray & hidden-window apps
    try_restore_matching_exe_window(target_exe_low, target_norm, false)
}

fn is_pid_foreground(pid: u32) -> bool {
    if pid == 0 {
        return false;
    }
    unsafe {
        let fg = GetForegroundWindow();
        if fg.0.is_null() {
            return false;
        }
        let mut fg_pid = 0u32;
        GetWindowThreadProcessId(fg, Some(&mut fg_pid));
        fg_pid == pid
    }
}

fn tray_click_events(version: u32, right_click: bool, double_click: bool) -> &'static [u32] {
    if double_click && !right_click {
        return match version == 4 {
            true => &[WM_LBUTTONDBLCLK],
            false => &[WM_LBUTTONDOWN, WM_LBUTTONUP, WM_LBUTTONDBLCLK, WM_LBUTTONUP],
        };
    }
    match (version == 4, right_click) {
        (true, true) => &[WM_CONTEXTMENU],
        (false, true) => &[WM_MOUSEMOVE, WM_RBUTTONDOWN, WM_RBUTTONUP],
        (true, false) => &[WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP, NIN_SELECT],
        (false, false) => &[WM_MOUSEMOVE, WM_LBUTTONDOWN, WM_LBUTTONUP],
    }
}

pub fn has_open_context_menu() -> bool {
    unsafe {
        let mut info = GUITHREADINFO {
            cbSize: std::mem::size_of::<GUITHREADINFO>() as u32,
            ..Default::default()
        };
        if GetGUIThreadInfo(0, &mut info).is_ok()
            && (info.flags & (GUI_INMENUMODE | GUI_POPUPMENUMODE)).0 != 0
        {
            return true;
        }
        // Some tray apps show the menu on a non-foreground thread.
        let menu_class = [35_u16, 51, 50, 55, 54, 56, 0]; // #32768
        let mut prev = None;
        while let Ok(menu) = FindWindowExW(None, prev, PCWSTR(menu_class.as_ptr()), PCWSTR::null()) {
            if IsWindowVisible(menu).as_bool() {
                return true;
            }
            prev = Some(menu);
        }
        false
    }
}

pub(crate) fn native_tray_name_matches(name: &str, item: &TrayAppItem) -> bool {
    let name = name.trim();
    !name.is_empty()
        && [&item.tooltip, &item.title].iter().any(|candidate| {
            name.eq_ignore_ascii_case(candidate.trim())
                || candidate
                    .lines()
                    .next()
                    .is_some_and(|line| name.eq_ignore_ascii_case(line.trim()))
        })
}

/// Sends the native tray gesture once. App activation and executable launching are separate actions.
pub fn click_tray_item(item: &TrayAppItem, right_click: bool) -> bool {
    click_tray_item_at(item, right_click, crate::windows::get_cursor_pos())
}

pub fn click_tray_item_at(item: &TrayAppItem, right_click: bool, pos: (i32, i32)) -> bool {
    click_tray_item_ex_at(item, right_click, false, pos)
}

/// Same as `click_tray_item_at`, with an optional double-click gesture: Windows
/// sends `WM_LBUTTONDBLCLK` (not a second `WM_LBUTTONDOWN`) on the second click,
/// and some apps (Steam) give single click and double click different meanings.
pub fn click_tray_item_ex_at(
    item: &TrayAppItem,
    right_click: bool,
    double_click: bool,
    pos: (i32, i32),
) -> bool {
    send_tray_click(item, right_click, double_click, pos).unwrap_or(false)
}

fn send_tray_click(
    item: &TrayAppItem,
    right_click: bool,
    double_click: bool,
    (x, y): (i32, i32),
) -> Option<bool> {
    let mut patched;
    // Always re-resolve against the live hook table before clicking: a legacy-toolbar
    // item can carry a stale callback_msg/hwnd after the app restarts or the taskbar
    // was rebuilt, and the hook table has the authoritative values.
    let item = if !item.is_system {
        patched = item.clone();
        crate::trayhook::enrich_item(&mut patched);
        &patched
    } else {
        item
    };
    unsafe {
        let hwnd = hwnd_from_isize(item.hwnd);
        if item.callback_msg == 0
            || hwnd.0.is_null()
            || !IsWindow(Some(hwnd)).as_bool()
            || (item.pid != 0 && !crate::windows::window_belongs_to_process(item.hwnd, item.pid))
        {
            return crate::native_tray::invoke_native_tray_icon(item, right_click);
        }
        let mut pid = item.pid;
        if pid == 0 {
            GetWindowThreadProcessId(hwnd, Some(&mut pid));
        }
        if pid != 0 {
            let _ = AllowSetForegroundWindow(pid);
        }
        if right_click {
            let _ = SetForegroundWindow(hwnd);
        }

        let wp_v3 = WPARAM(item.uid as usize);
        let wp_v4 = WPARAM(make_word_pair(x, y));
        let is_v4 = item.u_version == 4;

        for &ev in tray_click_events(item.u_version, right_click, double_click) {
            let sent = if is_v4 {
                let lp = LPARAM(make_word_pair(ev as i32, item.uid as i32) as isize);
                PostMessageW(Some(hwnd), item.callback_msg, wp_v4, lp)
            } else {
                PostMessageW(Some(hwnd), item.callback_msg, wp_v3, LPARAM(ev as isize))
            };
            if sent.is_err() {
                return Some(false);
            }
        }
        Some(true)
    }
}

/// Forwards pointer hover over a custom-drawn tray icon to the owning application,
/// mirroring the notification-area messages the Windows shell sends for the same gesture.
///
/// - `NOTIFYICON_VERSION_4` icons receive `NIN_POPUPOPEN` / `NIN_POPUPCLOSE` (with cursor
///   coordinates in `wParam` and the icon id + event in `lParam`), so applications that
///   provide a rich hover popup (for example QQ) show it instead of a plain tooltip.
/// - legacy (version 0 / 3) icons receive `WM_MOUSEMOVE` / `WM_MOUSELEAVE` through the
///   classic callback convention (`wParam` = icon id, `lParam` = mouse message).
///
/// Returns `false` when the icon has no callable owner window (for example Win11
/// XAML / UI Automation-only icons), in which case nothing is posted.
pub fn hover_tray_item_at(item: &TrayAppItem, entered: bool, (x, y): (i32, i32)) -> bool {
    let mut patched;
    // Resolve against the live hook table first: the callback target may have changed
    // since the tray snapshot was captured.
    let item = if !item.is_system {
        patched = item.clone();
        crate::trayhook::enrich_item(&mut patched);
        &patched
    } else {
        item
    };
    unsafe {
        let hwnd = hwnd_from_isize(item.hwnd);
        if item.callback_msg == 0
            || hwnd.0.is_null()
            || !IsWindow(Some(hwnd)).as_bool()
            || (item.pid != 0 && !crate::windows::window_belongs_to_process(item.hwnd, item.pid))
        {
            return false;
        }
        if item.u_version == 4 {
            let event = if entered { NIN_POPUPOPEN } else { NIN_POPUPCLOSE };
            let wp = WPARAM(make_word_pair(x, y));
            let lp = LPARAM(make_word_pair(event as i32, item.uid as i32) as isize);
            PostMessageW(Some(hwnd), item.callback_msg, wp, lp).is_ok()
        } else {
            let event = if entered { WM_MOUSEMOVE } else { WM_MOUSELEAVE_EVENT };
            PostMessageW(
                Some(hwnd),
                item.callback_msg,
                WPARAM(item.uid as usize),
                LPARAM(event as isize),
            )
            .is_ok()
        }
    }
}

/// Keeps a legacy (pre-v4) hover callback alive while the pointer stays over the icon.
/// The Windows shell sends a continuous stream of `WM_MOUSEMOVE` messages during a
/// hover; some applications (QQ) dismiss or skip their popup when only the initial move
/// arrives. Version 4 callbacks are event-based and must not be pulsed.
pub fn pulse_tray_hover(item: &TrayAppItem) -> bool {
    let mut patched;
    let item = if !item.is_system {
        patched = item.clone();
        crate::trayhook::enrich_item(&mut patched);
        &patched
    } else {
        item
    };
    unsafe {
        let hwnd = hwnd_from_isize(item.hwnd);
        if item.callback_msg == 0
            || hwnd.0.is_null()
            || !IsWindow(Some(hwnd)).as_bool()
            || (item.pid != 0 && !crate::windows::window_belongs_to_process(item.hwnd, item.pid))
        {
            return false;
        }
        if item.u_version == 4 {
            return true;
        }
        PostMessageW(
            Some(hwnd),
            item.callback_msg,
            WPARAM(item.uid as usize),
            LPARAM(WM_MOUSEMOVE as isize),
        )
        .is_ok()
    }
}

/// Same as [`hover_tray_item_at`] using the current cursor position as the hover point.
pub fn hover_tray_item(item: &TrayAppItem, entered: bool) -> bool {
    hover_tray_item_at(item, entered, crate::windows::get_cursor_pos())
}

/// Manages MacDesk's own system tray icon so users can always open Settings or Quit cleanly.
pub struct OwnTrayIcon {
    hwnd: HWND,
    uid: u32,
    added: bool,
}

impl OwnTrayIcon {
    pub fn add(hwnd: HWND, callback_msg: u32, tip: &str) -> Self {
        let mut nid = NOTIFYICONDATAW {
            cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
            hWnd: hwnd,
            uID: 0x4D44,
            uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
            uCallbackMessage: callback_msg,
            ..Default::default()
        };
        unsafe {
            if let Ok(icon) = LoadIconW(None, IDI_APPLICATION) {
                nid.hIcon = icon;
            }
        }
        let wide = to_wide(tip);
        let n = wide.len().min(nid.szTip.len());
        nid.szTip[..n].copy_from_slice(&wide[..n]);
        let added = unsafe { Shell_NotifyIconW(NIM_ADD, &nid).as_bool() };
        Self {
            hwnd,
            uid: 0x4D44,
            added,
        }
    }
}

impl Drop for OwnTrayIcon {
    fn drop(&mut self) {
        if self.added {
            let nid = NOTIFYICONDATAW {
                cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
                hWnd: self.hwnd,
                uID: self.uid,
                ..Default::default()
            };
            unsafe {
                let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hidden_untitled_chromium_host_is_not_a_restorable_chat_window() {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, RegisterClassW, UnregisterClassW,
            WINDOW_EX_STYLE, WNDCLASSW, WS_OVERLAPPEDWINDOW,
        };
        unsafe extern "system" fn fixture_proc(
            hwnd: HWND,
            msg: u32,
            wp: WPARAM,
            lp: LPARAM,
        ) -> windows::Win32::Foundation::LRESULT {
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        unsafe {
            let class = to_wide("Chrome_WidgetWin_1");
            let module = GetModuleHandleW(None).unwrap();
            assert_ne!(
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(fixture_proc),
                    hInstance: module.into(),
                    lpszClassName: PCWSTR(class.as_ptr()),
                    ..Default::default()
                }),
                0
            );
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                800,
                600,
                None,
                None,
                Some(module.into()),
                None,
            )
            .unwrap();
            let score = score_restorable_window(hwnd);
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(PCWSTR(class.as_ptr()), Some(module.into()));
            assert_eq!(
                score, 0,
                "do not show a renderer host as the chat application's main window"
            );
        }
    }

    #[test]
    fn overlapping_chat_clicks_only_dispatch_once_and_allow_a_later_retry() {
        use std::sync::mpsc::sync_channel;
        use std::time::Duration;

        let group = crate::windows::tray_chat_group_for_exe_path("Weixin.exe").unwrap();
        let alias = crate::windows::tray_chat_group_for_exe_path("WeChat.exe").unwrap();
        let (started, waiting) = sync_channel(1);
        let (release, blocked) = sync_channel(1);
        let first = std::thread::spawn(move || {
            with_chat_wake(group, || {
                started.send(()).unwrap();
                blocked.recv_timeout(Duration::from_secs(3)).unwrap();
            });
        });
        waiting.recv_timeout(Duration::from_secs(3)).unwrap();
        with_chat_wake(alias, || panic!("duplicate activation or launch"));
        let mut calls = Vec::new();
        with_chat_wake("qq", || calls.push("qq"));
        release.send(()).unwrap();
        first.join().unwrap();
        with_chat_wake(alias, || calls.push(alias));
        assert_eq!(calls, ["qq", "wechat"]);
    }

    #[test]
    fn hidden_chat_window_needs_its_own_activation_before_it_accepts_input() {
        use windows::Win32::Foundation::LRESULT;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GWLP_USERDATA, MSG,
            PM_REMOVE, PeekMessageW, RegisterClassW, SW_HIDE, SW_SHOWNOACTIVATE, SendMessageW,
            SetWindowLongPtrW, ShowWindow, UnregisterClassW, WINDOW_EX_STYLE, WM_APP, WM_CHAR,
            WM_HOTKEY, WNDCLASSW, WS_OVERLAPPEDWINDOW,
        };
        const TRAY: u32 = WM_APP + 73;
        // Model a client whose own hotkey/tray handler must resume input. SW_SHOW alone
        // cannot transition the client's internal state. No global hotkey is registered.
        unsafe extern "system" fn client(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
            unsafe {
                match msg {
                    WM_HOTKEY => {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 0);
                        let _ = ShowWindow(hwnd, SW_HIDE);
                    }
                    TRAY if lp.0 as u32 == WM_LBUTTONUP => {
                        SetWindowLongPtrW(hwnd, GWLP_USERDATA, 1);
                        let _ = ShowWindow(hwnd, SW_SHOWNOACTIVATE);
                    }
                    WM_CHAR => return LRESULT(GetWindowLongPtrW(hwnd, GWLP_USERDATA)),
                    _ => return DefWindowProcW(hwnd, msg, wp, lp),
                }
                LRESULT(0)
            }
        }
        unsafe {
            let class = to_wide("mmui::MainWindow");
            let module = GetModuleHandleW(None).unwrap();
            assert_ne!(
                RegisterClassW(&WNDCLASSW {
                    lpfnWndProc: Some(client),
                    hInstance: module.into(),
                    lpszClassName: PCWSTR(class.as_ptr()),
                    ..Default::default()
                }),
                0
            );
            let hwnd = CreateWindowExW(
                WINDOW_EX_STYLE(0),
                PCWSTR(class.as_ptr()),
                PCWSTR::null(),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                480,
                320,
                None,
                None,
                Some(module.into()),
                None,
            )
            .unwrap();
            let pid = GetCurrentProcessId();
            let item = TrayAppItem {
                hwnd: hwnd_to_isize(hwnd),
                pid,
                callback_msg: TRAY,
                uid: 42,
                ..Default::default()
            };
            let accepts_input = || SendMessageW(hwnd, WM_CHAR, Some(WPARAM(65)), None).0 != 0;
            SendMessageW(hwnd, TRAY, None, Some(LPARAM(WM_LBUTTONUP as isize)));
            assert!(IsWindowVisible(hwnd).as_bool() && accepts_input());
            SendMessageW(hwnd, WM_HOTKEY, None, None);
            assert!(!IsWindowVisible(hwnd).as_bool() && !accepts_input());
            // Exact fixture path only. Never look for another user's WeChat installation.
            let exe = query_pid_exe(pid).to_ascii_lowercase();
            assert!(!exe.is_empty());
            // With no icon the caller must launch the original shortcut. A real
            // tray scan must still be able to discover this hidden main window.
            assert!(score_restorable_window(hwnd) > 0);
            let forced = try_wake_chat_app(&exe, "", Vec::new);
            // ShowWindowAsync posts to the owning UI thread. Drain only this fixture.
            let mut pending = MSG::default();
            while PeekMessageW(&mut pending, Some(hwnd), 0, 0, PM_REMOVE).as_bool() {
                DispatchMessageW(&pending);
            }
            let stale = IsWindowVisible(hwnd).as_bool() && !accepts_input();
            let item = TrayAppItem {
                exe_path: exe.clone(),
                ..item
            };
            assert!(try_wake_chat_app(&exe, "", || vec![item]));
            assert!(
                !IsWindowVisible(hwnd).as_bool(),
                "the tray callback is still queued"
            );
            let mut msg = MSG::default();
            while PeekMessageW(&mut msg, Some(hwnd), TRAY, TRAY, PM_REMOVE).as_bool() {
                DispatchMessageW(&msg);
            }
            let resumed = IsWindowVisible(hwnd).as_bool() && accepts_input();
            let _ = DestroyWindow(hwnd);
            let _ = UnregisterClassW(PCWSTR(class.as_ptr()), Some(module.into()));
            assert!(
                !forced && !stale,
                "forced={forced}, visible without input={stale}"
            );
            assert!(resumed, "the client must own both visibility and input");
        }
    }

    #[test]
    fn native_tray_click_never_escalates_to_double_click_or_app_activation() {
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DestroyWindow, MSG, PM_REMOVE, PeekMessageW, WM_APP, WM_LBUTTONDBLCLK,
            WS_OVERLAPPEDWINDOW,
        };

        unsafe {
            let class = to_wide("STATIC");
            let title = to_wide("MacDesk native tray callback fixture");
            let hwnd = CreateWindowExW(
                WS_EX_NOACTIVATE | WS_EX_TOOLWINDOW,
                PCWSTR(class.as_ptr()),
                PCWSTR(title.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                100,
                100,
                480,
                320,
                None,
                None,
                None,
                None,
            )
            .expect("create native callback window");
            struct WindowGuard(HWND);
            impl Drop for WindowGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = DestroyWindow(self.0);
                    }
                }
            }
            let _guard = WindowGuard(hwnd);
            let callback = WM_APP + 71;
            for version in [0, 4] {
                for right_click in [false, true] {
                    let item = TrayAppItem {
                        hwnd: hwnd_to_isize(hwnd),
                        uid: 42,
                        callback_msg: callback,
                        u_version: version,
                        pid: GetCurrentProcessId(),
                        ..Default::default()
                    };
                    assert!(click_tray_item(&item, right_click));
                    let mut msg = MSG::default();
                    let mut events = Vec::new();
                    while PeekMessageW(&mut msg, Some(hwnd), callback, callback, PM_REMOVE)
                        .as_bool()
                    {
                        let event = if version == 4 {
                            assert_eq!((msg.lParam.0 as u32) >> 16, 42);
                            (msg.lParam.0 as u32) & 0xffff
                        } else {
                            assert_eq!(msg.wParam.0, 42);
                            msg.lParam.0 as u32
                        };
                        events.push(event);
                    }
                    assert!(
                        !events.contains(&WM_LBUTTONDBLCLK),
                        "single click must never become double click"
                    );
                    let action = if right_click {
                        if version == 4 {
                            WM_CONTEXTMENU
                        } else {
                            WM_RBUTTONUP
                        }
                    } else {
                        WM_LBUTTONUP
                    };
                    assert_eq!(events.iter().filter(|&&event| event == action).count(), 1);
                    assert!(
                        !IsWindowVisible(hwnd).as_bool(),
                        "tray gesture must not restore a main window"
                    );
                }
            }
        }
    }

    #[test]
    fn double_click_events_are_distinct_from_single_click() {
        let v3_single = tray_click_events(0, false, false);
        let v3_double = tray_click_events(0, false, true);
        assert!(!v3_single.contains(&WM_LBUTTONDBLCLK));
        assert!(v3_double.contains(&WM_LBUTTONDBLCLK));
        assert_eq!(v3_double[v3_double.len() - 1], WM_LBUTTONUP);
        let v4_double = tray_click_events(4, false, true);
        assert_eq!(v4_double, &[WM_LBUTTONDBLCLK]);
        // Right click is never turned into a double click.
        assert_eq!(
            tray_click_events(0, true, true),
            tray_click_events(0, true, false)
        );
        assert_eq!(
            tray_click_events(4, true, true),
            tray_click_events(4, true, false)
        );
    }

    #[test]
    fn double_click_sends_the_double_click_message() {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, PeekMessageW, RegisterClassW,
            UnregisterClassW, MSG, PM_REMOVE, WM_APP, WNDCLASSW, WS_OVERLAPPEDWINDOW,
        };
        unsafe extern "system" fn fixture_proc(
            hwnd: HWND,
            msg: u32,
            wp: WPARAM,
            lp: LPARAM,
        ) -> windows::Win32::Foundation::LRESULT {
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        unsafe {
            let class_name = to_wide("MacDeskTrayDoubleClickFixture");
            let module = GetModuleHandleW(None).unwrap();
            let atom = RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(fixture_proc),
                hInstance: module.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            });
            assert_ne!(atom, 0);
            let hwnd = CreateWindowExW(
                Default::default(),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(class_name.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                100,
                100,
                None,
                None,
                None,
                None,
            )
            .expect("create native callback window");
            struct WindowGuard(HWND);
            impl Drop for WindowGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = DestroyWindow(self.0);
                    }
                }
            }
            let _guard = WindowGuard(hwnd);
            let callback = WM_APP + 72;
            for version in [0, 4] {
                let item = TrayAppItem {
                    hwnd: hwnd_to_isize(hwnd),
                    uid: 42,
                    callback_msg: callback,
                    u_version: version,
                    pid: GetCurrentProcessId(),
                    ..Default::default()
                };
                assert!(click_tray_item_ex_at(&item, false, true, (10, 20)));
                let mut msg = MSG::default();
                let mut events = Vec::new();
                while PeekMessageW(&mut msg, Some(hwnd), callback, callback, PM_REMOVE).as_bool() {
                    events.push(msg.lParam.0 as u32 & 0xffff);
                }
                assert!(
                    events.contains(&WM_LBUTTONDBLCLK),
                    "version {version}: double click must send WM_LBUTTONDBLCLK"
                );
            }
            let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(module.into()));
        }
    }

    #[test]
    fn hover_forwarding_uses_version_specific_notification_messages() {
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;
        use windows::Win32::UI::WindowsAndMessaging::{
            CreateWindowExW, DefWindowProcW, DestroyWindow, PeekMessageW, RegisterClassW,
            UnregisterClassW, MSG, PM_REMOVE, WM_APP, WNDCLASSW, WS_OVERLAPPEDWINDOW,
        };
        unsafe extern "system" fn fixture_proc(
            hwnd: HWND,
            msg: u32,
            wp: WPARAM,
            lp: LPARAM,
        ) -> windows::Win32::Foundation::LRESULT {
            unsafe { DefWindowProcW(hwnd, msg, wp, lp) }
        }
        unsafe {
            let class_name = to_wide("MacDeskTrayHoverFixture");
            let module = GetModuleHandleW(None).unwrap();
            let atom = RegisterClassW(&WNDCLASSW {
                lpfnWndProc: Some(fixture_proc),
                hInstance: module.into(),
                lpszClassName: PCWSTR(class_name.as_ptr()),
                ..Default::default()
            });
            assert_ne!(atom, 0);
            let hwnd = CreateWindowExW(
                Default::default(),
                PCWSTR(class_name.as_ptr()),
                PCWSTR(class_name.as_ptr()),
                WS_OVERLAPPEDWINDOW,
                0,
                0,
                100,
                100,
                None,
                None,
                None,
                None,
            )
            .expect("create native hover fixture window");
            struct WindowGuard(HWND);
            impl Drop for WindowGuard {
                fn drop(&mut self) {
                    unsafe {
                        let _ = DestroyWindow(self.0);
                    }
                }
            }
            let _guard = WindowGuard(hwnd);
            let callback = WM_APP + 73;
            let drain = |hwnd: HWND| -> Vec<(usize, isize)> {
                let mut msg = MSG::default();
                let mut out = Vec::new();
                while PeekMessageW(&mut msg, Some(hwnd), callback, callback, PM_REMOVE).as_bool() {
                    out.push((msg.wParam.0, msg.lParam.0));
                }
                out
            };
            // Version 4: wParam = cursor x/y, lParam = event | (uid << 16).
            let v4 = TrayAppItem {
                hwnd: hwnd_to_isize(hwnd),
                uid: 42,
                callback_msg: callback,
                u_version: 4,
                pid: GetCurrentProcessId(),
                ..Default::default()
            };
            assert!(hover_tray_item_at(&v4, true, (1200, 8)));
            assert!(hover_tray_item_at(&v4, false, (1300, 9)));
            let events = drain(hwnd);
            assert_eq!(events.len(), 2);
            let (wp, lp) = events[0];
            assert_eq!((wp & 0xffff) as u16 as i16, 1200);
            assert_eq!((wp >> 16) as u16 as i16, 8);
            assert_eq!((lp as u32) & 0xffff, NIN_POPUPOPEN);
            assert_eq!((lp as u32) >> 16, 42);
            let (wp, lp) = events[1];
            assert_eq!((wp & 0xffff) as u16 as i16, 1300);
            assert_eq!((wp >> 16) as u16 as i16, 9);
            assert_eq!((lp as u32) & 0xffff, NIN_POPUPCLOSE);
            assert_eq!((lp as u32) >> 16, 42);
            // Version 4 icons must never receive repeated popup-open events.
            assert!(pulse_tray_hover(&v4));
            assert!(drain(hwnd).is_empty());
            // Legacy versions: wParam = uid, lParam = mouse message.
            for version in [0, 3] {
                let legacy = TrayAppItem { u_version: version, ..v4.clone() };
                assert!(hover_tray_item_at(&legacy, true, (10, 20)));
                assert!(hover_tray_item_at(&legacy, false, (10, 20)));
                let events = drain(hwnd);
                assert_eq!(events.len(), 2);
                assert_eq!(events[0], (42usize, WM_MOUSEMOVE as isize));
                assert_eq!(events[1], (42usize, WM_MOUSELEAVE_EVENT as isize));
                // While hovered, legacy icons receive repeated WM_MOUSEMOVE callbacks.
                for _ in 0..3 {
                    assert!(pulse_tray_hover(&legacy));
                }
                let pulses = drain(hwnd);
                assert_eq!(pulses.len(), 3);
                assert!(pulses.iter().all(|e| *e == (42usize, WM_MOUSEMOVE as isize)));
            }
            // UI Automation-only icons (no callback) must be rejected without posting.
            let uia = TrayAppItem { callback_msg: 0, ..v4.clone() };
            assert!(!hover_tray_item_at(&uia, true, (0, 0)));
            assert!(!pulse_tray_hover(&uia));
            assert!(drain(hwnd).is_empty());
            let _ = UnregisterClassW(PCWSTR(class_name.as_ptr()), Some(module.into()));
        }
    }

    #[test]
    fn native_tray_name_matching_requires_an_exact_tooltip_or_title() {
        let item = TrayAppItem {
            title: "PixPin".into(),
            tooltip: "PixPin\n单击截图".into(),
            ..Default::default()
        };
        assert!(native_tray_name_matches("PixPin", &item));
        assert!(native_tray_name_matches("PixPin\n单击截图", &item));
        assert!(!native_tray_name_matches("PixPin Helper", &item));
        assert!(!native_tray_name_matches("Pin", &item));
        assert!(!native_tray_name_matches("", &item));
    }

    #[test]
    fn wechat_weixin_and_qq_aliases_match_excluding_helpers() {
        assert_eq!(normalize_wake_app_stem("weixin"), "wechat");
        assert_eq!(normalize_wake_app_stem("qqnt"), "qq");
        assert!(wake_exe_matches(
            "D:\\Tencent\\Weixin\\Weixin.exe",
            "c:\\program files\\tencent\\wechat\\wechat.exe",
            "wechat"
        ));
        assert!(!wake_exe_matches(
            "D:\\Tencent\\WeChat\\WeChatAppEx.exe",
            "d:\\tencent\\wechat\\wechat.exe",
            "wechat"
        ));
        assert!(!wake_exe_matches(
            "C:\\Program Files (x86)\\Steam\\bin\\cef\\steamwebhelper.exe",
            "c:\\program files (x86)\\steam\\steam.exe",
            "steam"
        ));
    }

    #[test]
    fn multi_window_apps_do_not_hijack_launch() {
        assert!(is_multi_window_launch_app("msedge"));
        assert!(is_multi_window_launch_app("chrome"));
        assert!(is_multi_window_launch_app("windowsterminal"));
        assert!(!is_multi_window_launch_app("wechat"));
        assert!(!is_multi_window_launch_app("qq"));
        assert!(!is_multi_window_launch_app("dingtalk"));
        assert!(!is_multi_window_launch_app("cloudmusic"));
    }

    #[test]
    fn win11_known_folder_guid_expansion_works() {
        let p = expand_known_folder_guid(
            "{6D809377-6AF0-444B-8957-A3773F02200E}\\Tencent\\Weixin\\Weixin.exe",
        );
        assert!(p.ends_with("\\Tencent\\Weixin\\Weixin.exe"));
        assert!(!p.starts_with('{'));
        assert_eq!(
            expand_known_folder_guid("D:\\qq\\QQ.exe"),
            "D:\\qq\\QQ.exe"
        );
    }
}
