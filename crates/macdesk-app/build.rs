use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

fn find_rc_exe() -> Option<PathBuf> {
    if Command::new("rc.exe").arg("/?").output().is_ok() {
        return Some(PathBuf::from("rc.exe"));
    }
    let kits = Path::new(r"C:\Program Files (x86)\Windows Kits\10\bin");
    if let Ok(rd) = fs::read_dir(kits) {
        let mut candidates: Vec<PathBuf> = rd
            .flatten()
            .map(|e| e.path().join("x64").join("rc.exe"))
            .filter(|p| p.exists())
            .collect();
        candidates.sort();
        if let Some(last) = candidates.pop() {
            return Some(last);
        }
    }
    None
}

fn main() {
    println!("cargo:rerun-if-changed=../../assets/macdesk.ico");
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=macdesk.manifest");

    if env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("windows") {
        return;
    }

    let manifest_dir = PathBuf::from(env::var("CARGO_MANIFEST_DIR").unwrap_or_default());
    let ico_path = manifest_dir.join("..").join("..").join("assets").join("macdesk.ico");
    if !ico_path.exists() {
        return;
    }

    let Some(rc_exe) = find_rc_exe() else {
        return;
    };

    let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap_or_default());
    let local_ico = out_dir.join("macdesk.ico");
    let rc_file = out_dir.join("macdesk_icon.rc");
    let res_file = out_dir.join("macdesk_icon.res");

    if fs::copy(&ico_path, &local_ico).is_err() {
        return;
    }

    let ver = env::var("CARGO_PKG_VERSION").unwrap_or_else(|_| "1.3.0".into());
    let nums: Vec<u16> = ver
        .split('.')
        .map(|s| s.parse::<u16>().unwrap_or(0))
        .collect();
    let (v0, v1, v2) = (
        nums.first().copied().unwrap_or(1),
        nums.get(1).copied().unwrap_or(3),
        nums.get(2).copied().unwrap_or(0),
    );

    // Only the desktop executable opts into the segment heap.
    let arch = match env::var("CARGO_CFG_TARGET_ARCH").as_deref() {
        Ok("x86_64") => "amd64",
        Ok("aarch64") => "arm64",
        Ok("x86") => "x86",
        Ok("arm") => "arm",
        _ => return,
    };
    let manifest = include_str!("macdesk.manifest")
        .replace("@ARCH@", arch)
        .replace("@VERSION@", &format!("{v0}.{v1}.{v2}.0"));
    fs::write(out_dir.join("macdesk.manifest"), manifest).expect("write desktop manifest");

    let rc_src = format!(
        r#"1 ICON "macdesk.ico"
1 24 "macdesk.manifest"
1 VERSIONINFO
FILEVERSION {v0},{v1},{v2},0
PRODUCTVERSION {v0},{v1},{v2},0
BEGIN
  BLOCK "StringFileInfo"
  BEGIN
    BLOCK "040904B0"
    BEGIN
      VALUE "ProductName", "MacDesk"
      VALUE "FileDescription", "MacDesk Native Desktop Shell (Pure Rust 180Hz)"
      VALUE "FileVersion", "{ver}"
      VALUE "ProductVersion", "{ver}"
      VALUE "CompanyName", "ibi6"
    END
  END
  BLOCK "VarFileInfo"
  BEGIN
    VALUE "Translation", 0x0409, 1200
  END
END
"#
    );

    if fs::write(&rc_file, rc_src).is_err() {
        return;
    }
    let status = Command::new(&rc_exe)
        .current_dir(&out_dir)
        .arg("/nologo")
        .arg("/fo")
        .arg("macdesk_icon.res")
        .arg("macdesk_icon.rc")
        .status();

    if status.is_ok_and(|s| s.success()) && res_file.exists() {
        println!("cargo:rustc-link-arg-bin=macdesk={}", res_file.display());
    }
}
