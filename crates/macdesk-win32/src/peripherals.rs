pub use crate::hid_battery::{
    has_sleeping_hid_peripherals, register_hid_device_notifications, HidNotifyGuard,
};
use crate::util::{from_wide_slice, to_wide};
use macdesk_core::state::{PeripheralBattery, PeripheralKind};
use std::collections::HashMap;
use std::sync::OnceLock;
use windows::core::{GUID, PCSTR, PCWSTR};
use windows::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_PropertyW, CM_Get_Device_ID_ListW, CM_Get_Device_ID_List_SizeW,
    CM_Locate_DevNodeW, CM_GETIDLIST_FILTER_ENUMERATOR, CM_GETIDLIST_FILTER_PRESENT,
    CM_LOCATE_DEVNODE_NORMAL, CR_BUFFER_SMALL, CR_SUCCESS,
};
use windows::Win32::Devices::Properties::{
    DEVPROPTYPE, DEVPROP_TYPE_BOOLEAN, DEVPROP_TYPE_BYTE, DEVPROP_TYPE_GUID,
    DEVPROP_TYPE_STRING, DEVPROP_TYPE_UINT32,
};
use windows::Win32::Foundation::DEVPROPKEY;
use windows::Win32::System::LibraryLoader::{GetProcAddress, LoadLibraryW};

// Official documented Windows PnP / Bluetooth Device Property Keys (clean-room MIT)
const PKEY_BT_BATTERY: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_values(
        0x104E_A319,
        0x6EE2,
        0x4701,
        [0xBD, 0x47, 0x8D, 0xDB, 0xF4, 0x25, 0xBB, 0xE5],
    ),
    pid: 2,
};

const PKEY_IS_CONNECTED: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_values(
        0x83DA_6326,
        0x97A6,
        0x4088,
        [0x94, 0x53, 0xA1, 0x92, 0x3F, 0x57, 0x3B, 0x29],
    ),
    pid: 15,
};

const PKEY_CONTAINER_ID: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_values(
        0x8C7E_D206,
        0x3F8A,
        0x4827,
        [0xB3, 0xAB, 0xAE, 0x9E, 0x1F, 0xAE, 0xFC, 0x6C],
    ),
    pid: 2,
};

const PKEY_FRIENDLY_NAME: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_values(
        0xA45C_254E,
        0xDF1C,
        0x4EFD,
        [0x80, 0x20, 0x67, 0xD1, 0x46, 0xA8, 0x50, 0xE0],
    ),
    pid: 14,
};

const PKEY_DEVICE_DESC: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_values(
        0xA45C_254E,
        0xDF1C,
        0x4EFD,
        [0x80, 0x20, 0x67, 0xD1, 0x46, 0xA8, 0x50, 0xE0],
    ),
    pid: 2,
};

const PKEY_DEVICE_CLASS: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_values(
        0xA45C_254E,
        0xDF1C,
        0x4EFD,
        [0x80, 0x20, 0x67, 0xD1, 0x46, 0xA8, 0x50, 0xE0],
    ),
    pid: 9,
};

const PKEY_BT_CLASS_OF_DEVICE: DEVPROPKEY = DEVPROPKEY {
    fmtid: GUID::from_values(
        0x2BD6_7D8B,
        0x8BEB,
        0x48D5,
        [0x87, 0xE0, 0x6C, 0xDA, 0x34, 0x28, 0x04, 0x0A],
    ),
    pid: 10,
};

unsafe fn read_devnode_prop(devinst: u32, key: &DEVPROPKEY) -> Option<(DEVPROPTYPE, Vec<u8>)> {
    let mut prop_type = DEVPROPTYPE(0);
    let mut len = 0u32;
    let cr = unsafe { CM_Get_DevNode_PropertyW(devinst, key, &mut prop_type, None, &mut len, 0) };
    if (cr != CR_BUFFER_SMALL && cr != CR_SUCCESS) || len == 0 || len > 8192 {
        return None;
    }
    let mut buf = vec![0u8; len as usize];
    let cr2 = unsafe {
        CM_Get_DevNode_PropertyW(
            devinst,
            key,
            &mut prop_type,
            Some(buf.as_mut_ptr()),
            &mut len,
            0,
        )
    };
    if cr2 == CR_SUCCESS {
        buf.truncate(len as usize);
        Some((prop_type, buf))
    } else {
        None
    }
}

unsafe fn read_devnode_string(devinst: u32, key: &DEVPROPKEY) -> Option<String> {
    let (ty, buf) = unsafe { read_devnode_prop(devinst, key)? };
    if ty != DEVPROP_TYPE_STRING || buf.len() < 2 {
        return None;
    }
    let wide: Vec<u16> = buf
        .chunks_exact(2)
        .map(|c| u16::from_le_bytes([c[0], c[1]]))
        .collect();
    let s = from_wide_slice(&wide).trim().to_string();
    if s.is_empty() { None } else { Some(s) }
}

unsafe fn read_devnode_u8(devinst: u32, key: &DEVPROPKEY) -> Option<u8> {
    let (ty, buf) = unsafe { read_devnode_prop(devinst, key)? };
    if ty == DEVPROP_TYPE_BYTE && !buf.is_empty() {
        Some(buf[0])
    } else if ty == DEVPROP_TYPE_UINT32 && buf.len() >= 4 {
        let v = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
        if v <= 100 { Some(v as u8) } else { None }
    } else {
        None
    }
}

unsafe fn read_devnode_bool(devinst: u32, key: &DEVPROPKEY) -> Option<bool> {
    let (ty, buf) = unsafe { read_devnode_prop(devinst, key)? };
    if ty == DEVPROP_TYPE_BOOLEAN && !buf.is_empty() {
        Some(buf[0] != 0)
    } else {
        None
    }
}

unsafe fn read_devnode_u32(devinst: u32, key: &DEVPROPKEY) -> Option<u32> {
    let (ty, buf) = unsafe { read_devnode_prop(devinst, key)? };
    if ty == DEVPROP_TYPE_UINT32 && buf.len() >= 4 {
        Some(u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]))
    } else {
        None
    }
}

unsafe fn read_devnode_guid_str(devinst: u32, key: &DEVPROPKEY) -> Option<String> {
    let (ty, buf) = unsafe { read_devnode_prop(devinst, key)? };
    if ty != DEVPROP_TYPE_GUID || buf.len() < 16 {
        return None;
    }
    let d1 = u32::from_le_bytes([buf[0], buf[1], buf[2], buf[3]]);
    let d2 = u16::from_le_bytes([buf[4], buf[5]]);
    let d3 = u16::from_le_bytes([buf[6], buf[7]]);
    if d1 == 0 && d2 == 0 && d3 == 0 && buf[8..16].iter().all(|&b| b == 0) {
        return None;
    }
    Some(format!(
        "{:08x}-{:04x}-{:04x}-{:02x}{:02x}-{:02x}{:02x}{:02x}{:02x}{:02x}{:02x}",
        d1, d2, d3, buf[8], buf[9], buf[10], buf[11], buf[12], buf[13], buf[14], buf[15]
    ))
}

fn enum_present_device_ids(enumerator: &str) -> Vec<String> {
    let filter = to_wide(enumerator);
    let flags = CM_GETIDLIST_FILTER_ENUMERATOR | CM_GETIDLIST_FILTER_PRESENT;
    let mut len = 0u32;
    let cr = unsafe { CM_Get_Device_ID_List_SizeW(&mut len, PCWSTR(filter.as_ptr()), flags) };
    if cr != CR_SUCCESS || len <= 1 || len > 512 * 1024 {
        return Vec::new();
    }
    let mut buf = vec![0u16; len as usize];
    let cr2 = unsafe { CM_Get_Device_ID_ListW(PCWSTR(filter.as_ptr()), &mut buf, flags) };
    if cr2 != CR_SUCCESS {
        return Vec::new();
    }
    let mut out = Vec::new();
    for slice in buf.split(|&ch| ch == 0) {
        if slice.is_empty() {
            break;
        }
        out.push(String::from_utf16_lossy(slice));
    }
    out
}

/// Strips verbose Windows Bluetooth service suffixes (`Hands-Free AG`, `Stereo`, `Avrcp 传输`, etc.)
/// so users see the crisp hardware name (e.g. `MCHOSE V9 PRO`).
pub(crate) fn clean_bluetooth_device_name(raw: &str) -> String {
    let mut s = raw.trim().to_string();
    const SUFFIXES: &[&str] = &[
        " Hands-Free AG Audio",
        " Hands-Free AG",
        " Hands-Free Audio",
        " Hands-Free",
        " Stereo",
        " Avrcp 传输",
        " Avrcp Transport",
        " AVRCP 传输",
        " AVRCP Transport",
        " Battery Service",
        " GATT Battery Service",
        " Low Energy GATT",
        " LE Generic Attribute Service",
        " Generic Access Profile",
    ];
    loop {
        let mut stripped = false;
        let low = s.to_ascii_lowercase();
        for suf in SUFFIXES {
            let suf_low = suf.to_ascii_lowercase();
            if low.ends_with(&suf_low) && s.len() > suf.len() {
                let new_len = s.len() - suf.len();
                if s.is_char_boundary(new_len) {
                    s.truncate(new_len);
                    s = s.trim().to_string();
                    stripped = true;
                    break;
                }
            }
        }
        if !stripped {
            break;
        }
    }
    s
}

fn is_generic_bt_placeholder(name: &str) -> bool {
    let low = name.trim().to_ascii_lowercase();
    low.is_empty()
        || low == "蓝牙外围设备"
        || low == "bluetooth peripheral device"
        || low.starts_with("bluetooth device")
        || low.starts_with("microsoft bluetooth")
        || low.starts_with("bluetooth low energy")
        || low.starts_with("bluetooth le generic")
        || low.starts_with("generic attribute")
        || low.starts_with("hid-compliant")
        || low.starts_with("符合 hid")
        || low == "battery service"
}

/// Classifies a peripheral device from Bluetooth Class-of-Device bitmask, Windows PnP classes,
/// service UUID hints, and cleaned product name.
pub(crate) fn classify_peripheral_kind(
    cod: Option<u32>,
    pnp_classes: &[String],
    instance_ids: &[String],
    name: &str,
) -> PeripheralKind {
    // 1. Authoritative Bluetooth Class of Device (CoD) major/minor bitfields
    if let Some(c) = cod {
        let major = (c >> 8) & 0x1F;
        let minor = (c >> 2) & 0x3F;
        match major {
            // 0x05 = Peripheral (Keyboard / Pointing / Gamepad)
            5 => {
                if (minor & 0x20) != 0 && (minor & 0x10) == 0 {
                    return PeripheralKind::Mouse;
                }
                if (minor & 0x10) != 0 && (minor & 0x20) == 0 {
                    return PeripheralKind::Keyboard;
                }
                let sub = minor & 0x0F;
                if sub == 1 || sub == 2 {
                    return PeripheralKind::Gamepad;
                }
                if sub == 5 || sub == 6 {
                    return PeripheralKind::Stylus;
                }
            }
            // 0x04 = Audio / Video
            4 => {
                return match minor {
                    5 | 8 | 10 => PeripheralKind::Speaker,
                    _ => PeripheralKind::Headphones,
                };
            }
            _ => {}
        }
    }

    // 2. Windows PnP device classes seen in the same container
    let mut has_mouse = false;
    let mut has_kb = false;
    let mut has_media = false;
    for cls in pnp_classes {
        match cls.to_ascii_lowercase().as_str() {
            "mouse" => has_mouse = true,
            "keyboard" => has_kb = true,
            "media" | "audioendpoint" => has_media = true,
            _ => {}
        }
    }
    if has_mouse && !has_kb {
        return PeripheralKind::Mouse;
    }
    if has_kb && !has_mouse {
        return PeripheralKind::Keyboard;
    }

    // 3. Name keywords (handles multi-mode HID combos like mouse/keyboard/headset/gamepad)
    let low = name.to_ascii_lowercase();
    if low.contains("mouse")
        || low.contains("鼠标")
        || low.contains("mx master")
        || low.contains("mx anywhere")
        || low.contains("superlight")
        || low.contains("viper")
        || low.contains("deathadder")
        || low.contains("basilisk")
        || low.contains("g pro")
        || low.contains("g304")
        || low.contains("g502")
        || low.contains("magic mouse")
        || low.contains("trackpad")
    {
        return PeripheralKind::Mouse;
    }
    if low.contains("keyboard")
        || low.contains("键盘")
        || low.contains("keychron")
        || low.contains("hhkb")
        || low.contains("nuphy")
        || low.contains("lofree")
        || low.contains("filco")
        || low.contains("leopold")
        || low.contains("mx keys")
        || low.contains("mx mechanical")
    {
        return PeripheralKind::Keyboard;
    }
    if low.contains("controller")
        || low.contains("gamepad")
        || low.contains("xbox")
        || low.contains("dualsense")
        || low.contains("dualshock")
        || low.contains("joy-con")
        || low.contains("pro controller")
        || low.contains("8bitdo")
        || low.contains("手柄")
    {
        return PeripheralKind::Gamepad;
    }
    if low.contains("speaker")
        || low.contains("soundlink")
        || low.contains("homepod")
        || low.contains("marshall")
        || low.contains("jbl flip")
        || low.contains("jbl charge")
        || low.contains("音箱")
        || low.contains("音响")
    {
        return PeripheralKind::Speaker;
    }
    if low.contains("pencil") || low.contains("stylus") || low.contains("surface pen") || low.contains("触控笔") {
        return PeripheralKind::Stylus;
    }
    if has_media
        || low.contains("airpods")
        || low.contains("earbuds")
        || low.contains("buds")
        || low.contains("headset")
        || low.contains("headphone")
        || low.contains("wh-1000")
        || low.contains("wf-1000")
        || low.contains("freebuds")
        || low.contains("quietcomfort")
        || low.contains("耳机")
    {
        return PeripheralKind::Headphones;
    }

    // 4. Service UUID fallback (A2DP 0000110B / HFP 0000111E -> Headphones)
    for id in instance_ids {
        let up = id.to_ascii_uppercase();
        if up.contains("0000111E") || up.contains("0000110B") || up.contains("00001108") {
            return PeripheralKind::Headphones;
        }
    }

    PeripheralKind::Device
}

#[derive(Default)]
struct ContainerAcc {
    best_name: String,
    best_name_score: i32,
    battery: Option<u8>,
    connected: bool,
    is_ble: bool,
    cod: Option<u32>,
    classes: Vec<String>,
    instance_ids: Vec<String>,
}

fn query_bluetooth_pnp_batteries(headphones: &mut Vec<(String, String)>) -> Vec<PeripheralBattery> {
    let mut containers: HashMap<String, ContainerAcc> = HashMap::new();

    for enumerator in ["BTHENUM", "BTHLE", "BTHLEDEVICE"] {
        let is_ble_enum = enumerator != "BTHENUM";
        for dev_id in enum_present_device_ids(enumerator) {
            let wide_id = to_wide(&dev_id);
            let mut devinst = 0u32;
            let cr = unsafe {
                CM_Locate_DevNodeW(&mut devinst, PCWSTR(wide_id.as_ptr()), CM_LOCATE_DEVNODE_NORMAL)
            };
            if cr != CR_SUCCESS || devinst == 0 {
                continue;
            }

            let cid = unsafe { read_devnode_guid_str(devinst, &PKEY_CONTAINER_ID) }
                .unwrap_or_else(|| dev_id.to_ascii_lowercase());
            let friendly = unsafe { read_devnode_string(devinst, &PKEY_FRIENDLY_NAME) };
            let desc = unsafe { read_devnode_string(devinst, &PKEY_DEVICE_DESC) };
            let cls = unsafe { read_devnode_string(devinst, &PKEY_DEVICE_CLASS) };
            let bat = unsafe { read_devnode_u8(devinst, &PKEY_BT_BATTERY) }.filter(|&b| b <= 100);
            let conn = unsafe { read_devnode_bool(devinst, &PKEY_IS_CONNECTED) }.unwrap_or(false);
            let cod = unsafe { read_devnode_u32(devinst, &PKEY_BT_CLASS_OF_DEVICE) };

            let acc = containers.entry(cid).or_default();
            acc.is_ble |= is_ble_enum;
            acc.connected |= conn;
            if let Some(b) = bat {
                // Keep valid battery level (if multiple nodes report, prefer connected node or latest non-zero)
                if acc.battery.is_none() || conn || (acc.battery == Some(0) && b > 0) {
                    acc.battery = Some(b);
                }
            }
            if acc.cod.is_none() && cod.is_some() {
                acc.cod = cod;
            }
            if let Some(c) = cls {
                if !acc.classes.iter().any(|x| x.eq_ignore_ascii_case(&c)) {
                    acc.classes.push(c);
                }
            }

            // Pick the cleanest human-readable device name across all sibling devnodes in this container
            let raw_candidate = friendly.or(desc).unwrap_or_default();
            let cleaned = clean_bluetooth_device_name(&raw_candidate);
            if !is_generic_bt_placeholder(&cleaned) {
                let mut name_score = 50;
                let id_up = dev_id.to_ascii_uppercase();
                if id_up.starts_with("BTHENUM\\DEV_") || id_up.starts_with("BTHLE\\DEV_") {
                    name_score += 100;
                }
                if cleaned == raw_candidate.trim() {
                    name_score += 20;
                }
                if conn {
                    name_score += 10;
                }
                if name_score > acc.best_name_score {
                    acc.best_name_score = name_score;
                    acc.best_name = cleaned;
                }
            }
            acc.instance_ids.push(dev_id);
        }
    }

    let mut out = Vec::new();
    for (cid, acc) in containers {
        if acc.battery.is_none() && !acc.connected { continue; }
        let name = if acc.best_name.is_empty() {
            "蓝牙设备".to_string()
        } else {
            acc.best_name
        };
        let kind = classify_peripheral_kind(acc.cod, &acc.classes, &acc.instance_ids, &name);
        if acc.connected && kind == PeripheralKind::Headphones {
            headphones.push((format!("bt:{cid}"), name.clone()));
        }
        let Some(percent) = acc.battery else { continue };
        out.push(PeripheralBattery {
            id: format!("bt:{cid}"),
            name,
            kind,
            percent,
            charging: false,
            connected: acc.connected,
            source: if acc.is_ble { "BLE" } else { "蓝牙" }.into(),
        });
    }
    out
}

#[repr(C)]
#[derive(Default, Clone, Copy)]
struct XInputBatteryInfo {
    battery_type: u8,
    battery_level: u8,
}

type XInputGetBatteryInfoFn =
    unsafe extern "system" fn(dw_user_index: u32, dev_type: u8, info: *mut XInputBatteryInfo) -> u32;

static XINPUT_BATTERY_FN: OnceLock<Option<XInputGetBatteryInfoFn>> = OnceLock::new();

fn load_xinput_battery_fn() -> Option<XInputGetBatteryInfoFn> {
    *XINPUT_BATTERY_FN.get_or_init(|| unsafe {
        for dll in ["xinput1_4.dll", "xinput9_1_0.dll"] {
            let w = to_wide(dll);
            if let Ok(hmod) = LoadLibraryW(PCWSTR(w.as_ptr())) {
                if let Some(proc_fn) =
                    GetProcAddress(hmod, PCSTR(b"XInputGetBatteryInformation\0".as_ptr()))
                {
                    return Some(std::mem::transmute::<
                        unsafe extern "system" fn() -> isize,
                        XInputGetBatteryInfoFn,
                    >(proc_fn));
                }
            }
        }
        None
    })
}

pub(crate) fn map_xinput_battery_level(level: u8) -> u8 {
    match level {
        0 => 5,  // BATTERY_LEVEL_EMPTY
        1 => 25, // BATTERY_LEVEL_LOW
        2 => 60, // BATTERY_LEVEL_MEDIUM
        _ => 95, // BATTERY_LEVEL_FULL
    }
}

fn query_xinput_gamepad_batteries() -> Vec<PeripheralBattery> {
    let Some(get_bat) = load_xinput_battery_fn() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for slot in 0u32..4 {
        let mut info = XInputBatteryInfo::default();
        let rc = unsafe { get_bat(slot, 0 /* BATTERY_DEVTYPE_GAMEPAD */, &mut info) };
        if rc != 0 {
            continue;
        }
        // 0 = DISCONNECTED, 1 = WIRED (no wireless battery), 2 = ALKALINE, 3 = NIMH, 0xFF = UNKNOWN
        if info.battery_type == 0 || info.battery_type == 1 {
            continue;
        }
        out.push(PeripheralBattery {
            id: format!("xinput:{slot}"),
            name: if slot == 0 {
                "无线手柄".into()
            } else {
                format!("无线手柄 #{}", slot + 1)
            },
            kind: PeripheralKind::Gamepad,
            percent: map_xinput_battery_level(info.battery_level),
            charging: false,
            connected: true,
            source: "手柄".into(),
        });
    }
    out
}

/// Queries all native Windows peripheral battery readings (Bluetooth Classic HFP, BLE GATT Battery
/// Service via Windows PnP cache, mainstream 2.4G USB HID mice/keyboards/gamepads, and wireless
/// XInput gamepads) with shared non-blocking handles and sleep-resilient caching.
pub fn query_peripheral_batteries() -> Vec<PeripheralBattery> {
    query_peripheral_snapshot().0
}

/// Some connected headsets expose no battery service. Keep them out of the battery list.
pub fn query_peripheral_snapshot() -> (Vec<PeripheralBattery>, Vec<(String, String)>) {
    let mut headphones = Vec::new();
    let mut all = query_bluetooth_pnp_batteries(&mut headphones);
    all.extend(query_xinput_gamepad_batteries());
    let existing_names: std::collections::HashSet<String> = all
        .iter()
        .map(|d| d.name.trim().to_ascii_lowercase())
        .collect();
    for hid_dev in crate::hid_battery::query_hid_peripheral_batteries() {
        let key = hid_dev.name.trim().to_ascii_lowercase();
        if !existing_names.contains(&key) {
            all.push(hid_dev);
        }
    }
    // Connected devices first, then lowest battery first (highlights devices needing charge!)
    all.sort_by(|a, b| {
        b.connected
            .cmp(&a.connected)
            .then_with(|| a.percent.cmp(&b.percent))
            .then_with(|| a.name.cmp(&b.name))
    });
    headphones.sort();
    (all, headphones)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cleans_bluetooth_suffixes_and_classifies_device_kinds() {
        assert_eq!(
            clean_bluetooth_device_name("MCHOSE V9 PRO Hands-Free AG"),
            "MCHOSE V9 PRO"
        );
        assert_eq!(
            clean_bluetooth_device_name("WH-1000XM5 Stereo"),
            "WH-1000XM5"
        );
        assert_eq!(
            clean_bluetooth_device_name("MX Master 3S Battery Service"),
            "MX Master 3S"
        );

        assert_eq!(
            classify_peripheral_kind(
                None,
                &["MEDIA".into()],
                &["BTHENUM\\{0000111E-0000-1000-8000-00805F9B34FB}".into()],
                "MCHOSE V9 PRO"
            ),
            PeripheralKind::Headphones
        );
        assert_eq!(
            classify_peripheral_kind(None, &["HIDClass".into()], &[], "MX Master 3S"),
            PeripheralKind::Mouse
        );
        assert_eq!(
            classify_peripheral_kind(None, &["HIDClass".into()], &[], "Keychron K2 Pro"),
            PeripheralKind::Keyboard
        );
        // Bluetooth CoD: Major 5 (Peripheral), Minor 0x20 (Pointing/Mouse) => (5 << 8) | (0x20 << 2)
        assert_eq!(
            classify_peripheral_kind(Some((5 << 8) | (0x20 << 2)), &[], &[], "Generic BT"),
            PeripheralKind::Mouse
        );
        // Bluetooth CoD: Major 4 (Audio), Minor 5 (Loudspeaker)
        assert_eq!(
            classify_peripheral_kind(Some((4 << 8) | (5 << 2)), &[], &[], "Desk Box"),
            PeripheralKind::Speaker
        );
        assert_eq!(map_xinput_battery_level(0), 5);
        assert_eq!(map_xinput_battery_level(1), 25);
        assert_eq!(map_xinput_battery_level(2), 60);
        assert_eq!(map_xinput_battery_level(3), 95);
    }

    #[test]
    fn query_peripheral_batteries_runs_cleanly_on_host() {
        let list = query_peripheral_batteries();
        for dev in &list {
            assert!(dev.percent <= 100);
            assert!(!dev.name.is_empty());
        }
    }
}
