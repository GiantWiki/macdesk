use crate::winhttp::{http_download_to_file, http_get_with_headers};
use anyhow::{Context, Result, ensure};
use macdesk_core::state::UpdateStatus;
use serde::Deserialize;
use std::cmp::Ordering;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
mod sha256;
use sha256::hash_file;

pub const GITHUB_REPO: &str = "ibi6/macdesk";
pub const GITHUB_URL: &str = "https://github.com/ibi6/macdesk";
pub const GITHUB_RELEASES_URL: &str = "https://github.com/ibi6/macdesk/releases";
pub const GITHUB_ISSUES_URL: &str = "https://github.com/ibi6/macdesk/issues";

#[derive(Debug, Deserialize)]
struct GhAsset {
    #[serde(default)]
    name: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    digest: Option<String>,
}

#[derive(Debug, Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    #[serde(default)]
    assets: Vec<GhAsset>,
}

/// MacDesk release tags consist of three numbers and an optional prerelease.
/// Numeric prerelease identifiers sort before text and by value, even above u64.
#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Identifier<'a> {
    Number(usize, &'a str),
    Text(&'a str),
}

#[derive(PartialEq, Eq, PartialOrd, Ord)]
enum Channel<'a> {
    Pre(Vec<Identifier<'a>>),
    Stable,
}

fn parse_version(tag: &str) -> Option<([u64; 3], Channel<'_>)> {
    let version = tag.strip_prefix(['v', 'V']).unwrap_or(tag);
    let (core, channel) = match version.split_once('-') {
        None => (version, Channel::Stable),
        Some((core, pre)) => {
            let mut ids = Vec::new();
            for id in pre.split('.') {
                if id.is_empty() || !id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-') {
                    return None;
                }
                if id.bytes().all(|b| b.is_ascii_digit()) {
                    if id.len() > 1 && id.starts_with('0') {
                        return None;
                    }
                    ids.push(Identifier::Number(id.len(), id));
                } else {
                    ids.push(Identifier::Text(id));
                }
            }
            (core, Channel::Pre(ids))
        }
    };
    let mut parts = core.split('.');
    let mut numbers = [0; 3];
    for number in &mut numbers {
        let part = parts.next()?;
        if !part.bytes().all(|b| b.is_ascii_digit()) || (part.len() > 1 && part.starts_with('0')) {
            return None;
        }
        *number = part.parse().ok()?;
    }
    parts.next().is_none().then_some((numbers, channel))
}

/// Invalid versions cannot trigger an upgrade.
pub fn compare_versions(a: &str, b: &str) -> Ordering {
    match (parse_version(a.trim()), parse_version(b.trim())) {
        (Some(a), Some(b)) => a.cmp(&b),
        _ => Ordering::Equal,
    }
}

pub fn apply_mirror(url: &str, mirror_prefix: &str) -> String {
    let p = mirror_prefix.trim();
    if p.is_empty() || (!p.starts_with("http://") && !p.starts_with("https://")) {
        return url.to_string();
    }
    let low = url.to_ascii_lowercase();
    if !low.starts_with("https://github.com/")
        && !low.starts_with("https://objects.githubusercontent.com/")
        && !low.starts_with("https://release-assets.githubusercontent.com/")
    {
        return url.to_string();
    }
    if p.ends_with('/') {
        format!("{p}{url}")
    } else {
        format!("{p}/{url}")
    }
}

/// The release workflow publishes exactly one portable x64 ZIP and SHA256SUMS.txt.
/// Only the package transfer may use the configured download mirror.
pub fn check_github_update(current_version: &str) -> UpdateStatus {
    check_release(current_version, |url, accept| {
        http_get_with_headers(url, &format!("Accept: {accept}\r\n"), 9_000)
    })
}

fn check_release(current: &str, get: impl Fn(&str, &str) -> Result<String>) -> UpdateStatus {
    let mut status = UpdateStatus {
        current_version: current.into(),
        checked_at: chrono::Local::now().format("%H:%M:%S").to_string(),
        release_url: GITHUB_RELEASES_URL.into(),
        ..Default::default()
    };
    let api = format!("https://api.github.com/repos/{GITHUB_REPO}/releases/latest");
    let fetch = |url: &str, accept: &str| -> Result<GhRelease> {
        let release: GhRelease = serde_json::from_str(&get(url, accept)?)?;
        ensure!(
            parse_version(&release.tag_name).is_some(),
            "GitHub 返回的版本号无效"
        );
        Ok(release)
    };
    // The web JSON endpoint can return just a tag when the API is rate limited.
    let release = fetch(&api, "application/vnd.github+json").or_else(|api_error| {
        fetch(&format!("{GITHUB_RELEASES_URL}/latest"), "application/json")
            .with_context(|| format!("GitHub API 请求失败（{api_error}），备用地址也无法读取"))
    });
    let release = match release {
        Ok(release) => release,
        Err(e) => {
            status.status_text = "检查更新失败".into();
            status.error = format!("{e:#}");
            return status;
        }
    };
    let tag = release.tag_name;
    let latest = tag.trim_start_matches(['v', 'V']);
    status.release_url = format!("{GITHUB_RELEASES_URL}/tag/{tag}");
    status.latest_version = latest.into();
    status.release_notes = release
        .body
        .as_deref()
        .unwrap_or_default()
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .take(4)
        .collect::<Vec<_>>()
        .join("\n");
    status.has_update = compare_versions(latest, current) == Ordering::Greater;
    if !status.has_update {
        status.status_text = format!("已是最新版本 v{current}（GitHub 最新 v{latest}）");
        return status;
    }

    let name = format!("MacDesk-{latest}-x64-Portable.zip");
    let asset = release.assets.iter().find(|a| a.name == name);
    if asset.is_none() && !release.assets.is_empty() {
        status.status_text = format!("v{latest} 未提供匹配的 x64 便携包，请查看发布页");
        return status;
    }
    let base = format!("{GITHUB_RELEASES_URL}/download/{tag}");
    status.asset_size = asset.map_or(0, |a| a.size);
    status.asset_url = format!("{base}/{name}");
    status.asset_sha256 = asset
        .and_then(|a| a.digest.as_deref())
        .and_then(expected_sha256);
    if status.asset_sha256.is_none() {
        match get(&format!("{base}/SHA256SUMS.txt"), "text/plain") {
            Ok(sums) => status.asset_sha256 = manifest_sha256(&sums, &name),
            Err(err) => status.error = format!("v{latest} 官方校验清单读取失败：{err:#}"),
        }
    }
    status.asset_name = name;
    status.status_text = if status.asset_sha256.is_some() {
        format!("发现新版本 v{latest}（当前 v{current}）")
    } else {
        format!("v{latest} 缺少有效的官方 SHA-256 校验值，请查看发布页手动下载")
    };
    status
}

/// Require a single unambiguous sha256sum entry for this exact filename.
fn manifest_sha256(body: &str, name: &str) -> Option<[u8; 32]> {
    let mut result = None;
    for line in body.trim_start_matches('\u{feff}').lines() {
        let mut fields = line.split_ascii_whitespace();
        let Some(hex) = fields.next() else { continue };
        let Some(file) = fields.next() else { continue };
        if file.strip_prefix('*').unwrap_or(file) != name {
            continue;
        }
        if fields.next().is_some() || result.is_some() {
            return None;
        }
        result = Some(parse_sha256(hex)?);
    }
    result
}

pub fn expected_sha256(digest: &str) -> Option<[u8; 32]> {
    let (algorithm, hex) = digest.trim().split_once(':')?;
    if !algorithm.eq_ignore_ascii_case("sha256") {
        return None;
    }
    parse_sha256(hex)
}

fn parse_sha256(hex: &str) -> Option<[u8; 32]> {
    if hex.len() != 64 || !hex.is_ascii() {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, b) in out.iter_mut().enumerate() {
        let hi = (hex.as_bytes()[i * 2] as char).to_digit(16)?;
        let lo = (hex.as_bytes()[i * 2 + 1] as char).to_digit(16)?;
        *b = (hi * 16 + lo) as u8;
    }
    Some(out)
}

fn to_hex(bytes: &[u8]) -> String {
    const DIGITS: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for &b in bytes {
        out.push(DIGITS[(b >> 4) as usize] as char);
        out.push(DIGITS[(b & 0x0f) as usize] as char);
    }
    out
}

/// Keep a read handle open through extraction so the verified ZIP cannot be
/// replaced or written while tar reads it.
fn verified_package(path: &Path, expected: [u8; 32]) -> Result<fs::File> {
    use std::os::windows::fs::OpenOptionsExt;
    use windows::Win32::Storage::FileSystem::FILE_SHARE_READ;
    let mut file = fs::OpenOptions::new()
        .read(true)
        .share_mode(FILE_SHARE_READ.0)
        .open(path)
        .with_context(|| format!("无法读取 {}", path.display()))?;
    let actual = hash_file(&mut file)?;
    if actual != expected {
        drop(file);
        fs::remove_file(path).context("更新包校验失败，无法清理，请手动删除后重试")?;
        anyhow::bail!(
            "更新包校验失败，已删除，请重新下载（期望 {}，实际 {}）",
            to_hex(&expected),
            to_hex(&actual)
        );
    }
    Ok(file)
}

pub fn download_release_asset(
    dir: &Path,
    asset_url: &str,
    asset_name: &str,
    mirror_prefix: &str,
    expected: [u8; 32],
) -> Result<PathBuf> {
    ensure!(
        asset_name.starts_with("MacDesk-")
            && asset_name.ends_with("-x64-Portable.zip")
            && asset_name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b".-_".contains(&b)),
        "无效的便携包文件名"
    );
    let dest = dir.join(asset_name);
    // A prior session may have finished this exact download. A cache miss
    // must not remove an older package before its replacement is verified.
    if dest.is_file()
        && let Ok(mut cached) = fs::File::open(&dest)
        && hash_file(&mut cached).is_ok_and(|actual| actual == expected)
    {
        return Ok(dest);
    }
    let incoming = dest.with_extension(format!("{}.download", std::process::id()));
    http_download_to_file(
        &apply_mirror(asset_url, mirror_prefix),
        &incoming,
        "",
        30_000,
    )?;
    let result = verified_package(&incoming, expected).and_then(|file| {
        drop(file);
        fs::rename(&incoming, &dest).context("无法保存校验通过的更新包")
    });
    if result.is_err() {
        let _ = fs::remove_file(&incoming);
    }
    result?;
    Ok(dest)
}

/// Windows ships bsdtar (`System32\tar.exe`, Windows 10 1803+) which extracts zip archives, so the
/// silent upgrade path needs no bundled decompressor.
fn tar_exe() -> PathBuf {
    let root = std::env::var("SystemRoot").unwrap_or_else(|_| "C:\\Windows".into());
    PathBuf::from(root).join("System32").join("tar.exe")
}

/// Extracts `zip` into `staging` and returns the folder that actually holds `macdesk.exe`
/// (GitHub zips usually wrap everything in one `MacDesk-x.y.z-Portable/` folder).
fn extract_update_zip(zip: &Path, staging: &Path) -> Result<PathBuf> {
    let tar = tar_exe();
    ensure!(tar.is_file(), "系统缺少 tar.exe，无法解压更新包");
    use std::os::windows::io::AsRawHandle;
    use std::os::windows::process::CommandExt;
    use windows::Win32::Foundation::{HANDLE, WAIT_OBJECT_0, WAIT_TIMEOUT};
    use windows::Win32::System::Threading::{CREATE_NO_WINDOW, WaitForSingleObject};
    let mut child = Command::new(&tar)
        .creation_flags(CREATE_NO_WINDOW.0)
        .arg("-xf")
        .arg(zip)
        .arg("-C")
        .arg(staging)
        .spawn()
        .context("启动 tar.exe 失败")?;
    // The installer runs on a joined worker. A stuck extractor must not block exit forever.
    let wait = unsafe { WaitForSingleObject(HANDLE(child.as_raw_handle()), 90_000) };
    if wait != WAIT_OBJECT_0 {
        let _ = child.kill();
        let _ = child.wait();
        ensure!(wait != WAIT_TIMEOUT, "更新包解压超时");
        anyhow::bail!("等待解压进程失败");
    }
    let status = child.wait()?;
    ensure!(
        status.success(),
        "更新包解压失败（tar 退出码 {:?}）",
        status.code()
    );
    if staging.join("macdesk.exe").is_file() {
        return Ok(staging.to_path_buf());
    }
    let mut nested = None;
    for entry in fs::read_dir(staging)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() && entry.path().join("macdesk.exe").is_file() {
            ensure!(nested.is_none(), "更新包包含多个程序目录");
            nested = Some(entry.path());
        }
    }
    nested.context("更新包里找不到 macdesk.exe")
}

pub fn install_dir() -> Result<PathBuf> {
    let mut dir = std::env::current_exe()?;
    ensure!(dir.pop(), "无法定位当前程序目录");
    Ok(dir)
}

/// Refuses installs we must never touch: source trees and Cargo build output would be polluted by a
/// release package, and a folder without the CrashGuard binary is not a MacDesk portable install.
pub fn can_replace_install_dir(install_dir: &Path) -> Result<()> {
    ensure!(
        install_dir.join("macdesk.exe").is_file(),
        "当前目录没有 macdesk.exe"
    );
    ensure!(
        install_dir.join("macdesk-guard.exe").is_file(),
        "当前目录缺少 macdesk-guard.exe，不像是 MacDesk 便携版"
    );
    ensure!(!install_dir.join("Cargo.toml").exists(), "拒绝覆盖源码目录");
    let text = install_dir
        .canonicalize()?
        .to_string_lossy()
        .to_ascii_lowercase();
    ensure!(
        !text.contains("\\target\\release")
            && !text.contains("\\target\\debug")
            && !install_dir.join(".cargo-lock").exists(),
        "拒绝覆盖 Cargo 构建产物目录"
    );
    Ok(())
}

/// Hold the verified ZIP open through extraction. A fresh staging directory on
/// the installation volume lets us move files without copying running binaries.
pub fn stage_portable_update(
    zip: &Path,
    install_dir: &Path,
    expected_sha256: [u8; 32],
) -> Result<PathBuf> {
    can_replace_install_dir(install_dir)?;
    let verified = verified_package(zip, expected_sha256)?;
    let staging = install_dir.join(format!(".macdesk-stage-{}", std::process::id()));
    fs::create_dir(&staging).context("无法创建独立的解压目录")?;
    let result =
        extract_update_zip(zip, &staging).and_then(|dir| replace_portable_files(&dir, install_dir));
    drop(verified);
    let _ = fs::remove_dir_all(&staging);
    result?;
    let _ = fs::remove_file(zip);
    Ok(install_dir.join("macdesk.exe"))
}

fn replace_portable_files(source: &Path, install: &Path) -> Result<()> {
    // Only update files shipped by MacDesk. Leave local configuration alone.
    let mut names = vec!["macdesk.exe", "macdesk-guard.exe"];
    for name in ["恢复Windows任务栏.bat", "readme.txt", "macdesk_trayhook.dll"] {
        if source.join(name).try_exists()? {
            names.push(name);
        }
    }
    for name in &names {
        let file = fs::symlink_metadata(source.join(name))
            .with_context(|| format!("更新包缺少 {name}"))?;
        ensure!(
            file.is_file() && file.len() > 0,
            "更新包中的 {name} 不是有效文件"
        );
        let target = install.join(name);
        if target.try_exists()? {
            ensure!(
                fs::symlink_metadata(&target)?.is_file(),
                "无法覆盖 {name}，目标不是普通文件"
            );
        }
    }

    let backup = install.join(".macdesk-backup");
    let previous = install.join(".macdesk-backup.previous");
    let had_backup = backup.try_exists()?;
    if had_backup {
        ensure!(fs::symlink_metadata(&backup)?.is_dir(), "备份位置不是目录");
        fs::rename(&backup, &previous).context("无法保留上一次备份，请先检查备份目录")?;
    }
    let mut moved = Vec::new();
    let result = (|| -> Result<()> {
        fs::create_dir(&backup).context("无法创建备份目录")?;
        for name in names {
            let target = install.join(name);
            let existed = target.try_exists()?;
            if existed {
                fs::rename(&target, backup.join(name))
                    .with_context(|| format!("无法备份 {name}"))?;
                // A failed replacement must restore this very file as well.
                moved.push((name, true));
            }
            fs::rename(source.join(name), &target).with_context(|| format!("无法写入 {name}"))?;
            if !existed {
                moved.push((name, false));
            }
        }
        Ok(())
    })();
    if let Err(err) = result {
        let mut failures = Vec::new();
        for (name, existed) in moved.into_iter().rev() {
            let target = install.join(name);
            let restored = if existed {
                fs::rename(backup.join(name), target)
            } else {
                fs::remove_file(target)
            };
            if let Err(e) = restored {
                failures.push(format!("{name}（{e}）"));
            }
        }
        if !failures.is_empty() {
            anyhow::bail!(
                "{err:#}。以下文件恢复失败，请保留备份目录 {} 并手动恢复：{}",
                backup.display(),
                failures.join("、")
            );
        }
        let _ = fs::remove_dir(&backup);
        if had_backup {
            fs::rename(&previous, &backup)
                .with_context(|| format!("{err:#}。上一次备份保留在 {}", previous.display()))?;
        }
        return Err(err);
    }
    if had_backup {
        let _ = fs::remove_dir_all(previous);
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKAGE: &str = "MacDesk-2.0.0-x64-Portable.zip";
    const API: &str = "https://api.github.com/repos/ibi6/macdesk/releases/latest";

    #[test]
    fn portable_upgrade_is_offered_only_to_older_versions() {
        let version = env!("CARGO_PKG_VERSION");
        for (installed, expected) in [("1.8.4", true), ("v1.8.4", true), (version, false)] {
            let status = check_release(installed, |_, _| Ok(serde_json::json!({
                "tag_name": format!("v{version}"),
                "assets": [{"name": format!("MacDesk-{version}-x64-Portable.zip"),
                            "digest": format!("sha256:{}", "ab".repeat(32)), "size": 2048}]
            }).to_string()));
            assert_eq!(status.has_update, expected);
            if expected { assert!(status.can_download()); }
        }
    }

    #[test]
    fn official_metadata_selects_the_exact_portable_asset_and_its_digest() {
        let status = check_release("1.0.0", |url, _| {
            assert_eq!(url, API, "no second request needed when digest is present");
            Ok(serde_json::json!({
                "tag_name": "v2.0.0",
                "body": "first\n\nsecond",
                "assets": [
                    {"name": "debug.zip", "digest": format!("sha256:{}", "22".repeat(32))},
                    {"name": PACKAGE, "digest": format!("sha256:{}", "ab".repeat(32)), "size": 1024}
                ]
            })
            .to_string())
        });
        assert!(status.can_download());
        assert_eq!(
            status.asset_url,
            format!("{GITHUB_RELEASES_URL}/download/v2.0.0/{PACKAGE}")
        );
        assert_eq!(status.asset_sha256, Some([0xab; 32]));
        assert_eq!(status.asset_size, 1024);
        assert_eq!(status.release_notes, "first\nsecond");
    }

    #[test]
    fn tag_only_fallback_requires_the_matching_official_manifest_entry() {
        let status = check_release("1.0.0", |url, _| {
            if url == API {
                anyhow::bail!("rate limited");
            }
            if url == format!("{GITHUB_RELEASES_URL}/latest") {
                return Ok(r#"{"tag_name":"v2.0.0"}"#.into());
            }
            assert_eq!(
                url,
                format!("{GITHUB_RELEASES_URL}/download/v2.0.0/SHA256SUMS.txt")
            );
            Ok(format!(
                "\u{feff}{}  other.zip\r\n{} *{PACKAGE}\r\n",
                "01".repeat(32),
                "BC".repeat(32)
            ))
        });
        assert!(status.can_download());
        assert_eq!(status.asset_sha256, Some([0xbc; 32]));
        let line = format!("{}  {PACKAGE}", "ab".repeat(32));
        for bad in [
            format!("{line}\n{line}"),
            format!("{line}.old"),
            format!("{line} extra"),
            format!("invalid {PACKAGE}"),
        ] {
            assert_eq!(manifest_sha256(&bad, PACKAGE), None);
        }
    }

    #[test]
    fn unavailable_checksum_or_missing_portable_asset_only_offers_manual_updates() {
        for name in [PACKAGE, "unrelated.zip"] {
            let status = check_release("1.0.0", |url, _| {
                if url == API {
                    return Ok(serde_json::json!({"tag_name": "v2.0.0", "assets": [{"name": name, "digest": null}]}).to_string());
                }
                assert_eq!(name, PACKAGE);
                anyhow::bail!("manifest unavailable")
            });
            assert!(status.has_update);
            assert_eq!(!status.error.is_empty(), name == PACKAGE);
            assert!(!status.can_download());
            assert_eq!(
                status.release_url,
                format!("{GITHUB_RELEASES_URL}/tag/v2.0.0")
            );
        }
    }

    #[test]
    fn invalid_tags_and_current_releases_never_request_a_package() {
        for tag in ["v1.0.0", "v1.2", "v2.0.0-", "v2.0.0/next", "v2.0.0-rc..1"] {
            let status = check_release("1.0.0", |url, _| {
                assert!(!url.contains("/download/"));
                Ok(serde_json::json!({"tag_name": tag}).to_string())
            });
            assert_eq!(status.error.is_empty(), tag == "v1.0.0");
            assert!(!status.has_update);
        }
    }

    #[test]
    fn asset_digest_is_parsed_strictly() {
        let good = "sha256:9d93a19a4c288382cf0871daad8f826509411c9edcb9122bc8c628ae566d6ef0";
        let parsed = expected_sha256(good).expect("valid digest");
        assert_eq!(parsed[0], 0x9d);
        assert_eq!(parsed[31], 0xf0);
        // Same digest in upper case and with padding is still the same digest.
        assert_eq!(
            expected_sha256(&format!("  {}  ", good.to_uppercase())),
            Some(parsed)
        );
        // Anything that is not `sha256:` + exactly 64 hex digits is refused.
        assert_eq!(expected_sha256(""), None);
        assert_eq!(expected_sha256("sha256:"), None);
        assert_eq!(
            expected_sha256(
                "sha512:9d93a19a4c288382cf0871daad8f826509411c9edcb9122bc8c628ae566d6ef0"
            ),
            None
        );
        assert_eq!(expected_sha256(&good[..good.len() - 1]), None);
        assert_eq!(
            expected_sha256(&good.replace("9d93", "9d9z")),
            None,
            "a non-hex digit must not parse"
        );
    }

    #[test]
    fn sha256_file_matches_the_standard_vectors() {
        fn sha256_file(path: &Path) -> Result<String> {
            hash_file(&mut fs::File::open(path)?).map(|digest| to_hex(&digest))
        }
        let tmp = std::env::temp_dir().join(format!("macdesk-sha-test-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        // FIPS 180-4 vectors for empty input and "abc".
        for (content, want) in [
            (
                &b""[..],
                "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
            ),
            (
                &b"abc"[..],
                "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad",
            ),
        ] {
            let path = tmp.join("input.bin");
            fs::write(&path, content).unwrap();
            assert_eq!(sha256_file(&path).unwrap(), want);
        }
        // Larger than one read chunk, so the streaming path is exercised.
        let path = tmp.join("big.bin");
        let big: Vec<u8> = (0..(3 * (1u32 << 20) + 12345))
            .map(|i| (i % 251) as u8)
            .collect();
        fs::write(&path, &big).unwrap();
        let digest = sha256_file(&path).unwrap();
        assert_eq!(
            digest,
            "1cdde29b8090c73a27338d4ca7cfd64e3a6433439643d9b311b5a8fb424d122b"
        );
        assert!(sha256_file(&tmp.join("missing.bin")).is_err());
        let _ = fs::remove_dir_all(&tmp);
    }

    #[test]
    fn cached_packages_are_reused_only_for_the_official_digest() {
        let dir = std::env::temp_dir().join(format!("macdesk-cache-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join(PACKAGE);
        fs::write(&dest, b"verified").unwrap();
        let expected = hash_file(&mut fs::File::open(&dest).unwrap()).unwrap();
        // An invalid URL ensures the cache hit never needs a request.
        assert_eq!(download_release_asset(&dir, "", PACKAGE, "", expected).unwrap(), dest);
        fs::write(&dest, b"replaced").unwrap();
        assert!(download_release_asset(&dir, "", PACKAGE, "", expected).is_err());
        assert_eq!(fs::read(&dest).unwrap(), b"replaced");
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn interrupted_or_invalid_transfers_leave_the_previous_package_intact() {
        use std::io::{BufRead, BufReader, Write};
        use std::net::TcpListener;
        use std::time::Duration;

        let dir = std::env::temp_dir().join(format!("macdesk-transfer-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        let dest = dir.join(PACKAGE);
        fs::write(&dest, b"old").unwrap();
        let expected =
            parse_sha256("ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad")
                .unwrap();
        for (code, size, body, valid) in [
            (503, 3, "abc", false),
            (200, 9, "abc", false),
            (200, 0, "", false),
            (200, 3, "bad", false),
            (200, 3, "abc", true),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let url = format!("http://{}/{PACKAGE}", listener.local_addr().unwrap());
            let server = std::thread::spawn(move || {
                let (mut socket, _) = listener.accept().unwrap();
                socket
                    .set_read_timeout(Some(Duration::from_secs(5)))
                    .unwrap();
                for line in BufReader::new(&socket).lines() {
                    if line.unwrap().is_empty() {
                        break;
                    }
                }
                write!(socket, "HTTP/1.1 {code} Test\r\nContent-Length: {size}\r\nConnection: close\r\n\r\n{body}").unwrap();
            });
            let outcome = download_release_asset(&dir, &url, PACKAGE, "", expected);
            assert_eq!(
                outcome.is_ok(),
                valid,
                "response {code} {body}: {outcome:?}"
            );
            server.join().unwrap();
            assert_eq!(
                fs::read(&dest).unwrap(),
                if valid { b"abc" } else { b"old" }
            );
            assert_eq!(
                fs::read_dir(&dir).unwrap().count(),
                1,
                "temporary file left behind"
            );
        }
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_tampered_package_is_deleted_and_reported() {
        let tmp = std::env::temp_dir().join(format!("macdesk-verify-test-{}", std::process::id()));
        fs::create_dir_all(&tmp).unwrap();
        let path = tmp.join("update.zip");
        fs::write(&path, b"legitimate package").unwrap();
        let good = expected_sha256(
            "sha256:e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855",
        )
        .unwrap();
        let matching = hash_file(&mut fs::File::open(&path).unwrap()).unwrap();
        verified_package(&path, matching).unwrap();
        assert!(path.exists());
        let err = verified_package(&path, good).unwrap_err().to_string();
        assert!(err.contains("校验失败"), "unexpected message: {err}");
        assert!(
            !path.exists(),
            "a package that failed verification must not stay on disk"
        );
        let _ = fs::remove_dir_all(&tmp);
    }
    #[test]
    fn semver_ordering_handles_v_prefix_and_prerelease() {
        assert_eq!(compare_versions("v2.1.0", "2.0.0"), Ordering::Greater);
        assert_eq!(compare_versions("2.0.0", "2.0.0-beta.1"), Ordering::Greater);
        assert_eq!(compare_versions("1.2.0", "2.0.0"), Ordering::Less);
        assert_eq!(compare_versions("v2.0.0", "2.0.0"), Ordering::Equal);
        assert_eq!(
            compare_versions("2.0.0-rc.10", "2.0.0-rc.2"),
            Ordering::Greater
        );
        assert_eq!(compare_versions("2.0.0-1", "2.0.0-alpha"), Ordering::Less);
    }

    #[test]
    fn failed_swap_restores_old_binaries_previous_backup_and_local_files() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = std::env::temp_dir().join(format!("macdesk-rollback-{}", std::process::id()));
        let install = root.join("install");
        let source = root.join("package");
        let backup = install.join(".macdesk-backup");
        fs::create_dir_all(&backup).unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::write(backup.join("macdesk.exe"), b"previous").unwrap();
        fs::write(install.join("config.json"), b"local").unwrap();
        for name in ["macdesk.exe", "macdesk-guard.exe"] {
            fs::write(install.join(name), b"original").unwrap();
            fs::write(source.join(name), b"replacement").unwrap();
        }
        // Holding the second source file prevents its move *after* both backups.
        let locked = fs::OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(source.join("macdesk-guard.exe"))
            .unwrap();
        let err = replace_portable_files(&source, &install).unwrap_err();
        assert!(
            err.to_string().contains("无法写入 macdesk-guard.exe"),
            "{err:#}"
        );
        drop(locked);
        for name in ["macdesk.exe", "macdesk-guard.exe"] {
            assert_eq!(fs::read(install.join(name)).unwrap(), b"original");
        }
        assert_eq!(fs::read(install.join("config.json")).unwrap(), b"local");
        assert_eq!(fs::read(backup.join("macdesk.exe")).unwrap(), b"previous");
        assert!(!install.join(".macdesk-backup.previous").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn locked_optional_hook_rolls_back_both_executables() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = std::env::temp_dir().join(format!("macdesk-hook-rollback-{}", std::process::id()));
        let install = root.join("install");
        let source = root.join("package");
        fs::create_dir(&root).unwrap();
        fs::create_dir(&install).unwrap();
        fs::create_dir(&source).unwrap();
        let names = ["macdesk.exe","macdesk-guard.exe","macdesk_trayhook.dll"];
        for name in names {
            fs::write(install.join(name), b"original").unwrap();
            fs::write(source.join(name), b"replacement").unwrap();
        }
        let held = fs::OpenOptions::new().read(true).share_mode(0)
            .open(install.join("macdesk_trayhook.dll")).unwrap();
        assert!(replace_portable_files(&source, &install).is_err());
        drop(held);
        for name in names {
            assert_eq!(fs::read(install.join(name)).unwrap(), b"original");
        }
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn incomplete_packages_are_rejected_before_replacing_any_file() {
        let root = std::env::temp_dir().join(format!("macdesk-incomplete-{}", std::process::id()));
        let install = root.join("install");
        let source = root.join("package");
        fs::create_dir_all(&install).unwrap();
        fs::create_dir_all(&source).unwrap();
        fs::write(install.join("macdesk.exe"), b"original").unwrap();
        fs::write(source.join("macdesk.exe"), b"replacement").unwrap();
        assert!(replace_portable_files(&source, &install).is_err());
        fs::write(source.join("macdesk-guard.exe"), b"").unwrap();
        assert!(replace_portable_files(&source, &install).is_err());
        assert_eq!(fs::read(install.join("macdesk.exe")).unwrap(), b"original");
        assert!(!install.join(".macdesk-backup").exists());
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn portable_update_swaps_binaries_backs_up_and_deletes_the_package() {
        let root = std::env::temp_dir().join(format!("macdesk-update-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let install = root.join("Portable");
        let pkg = root.join("package");
        fs::create_dir_all(&install).unwrap();
        fs::create_dir_all(&pkg).unwrap();
        fs::write(install.join("macdesk.exe"), b"old app").unwrap();
        fs::write(install.join("macdesk-guard.exe"), b"old guard").unwrap();
        fs::write(pkg.join("macdesk.exe"), b"new app").unwrap();
        fs::write(pkg.join("macdesk-guard.exe"), b"new guard").unwrap();
        fs::write(pkg.join("readme.txt"), b"notes").unwrap();
        fs::write(pkg.join("macdesk_trayhook.dll"), b"new hook").unwrap();
        fs::write(install.join("macdesk_trayhook.dll"), b"old hook").unwrap();
        if !tar_exe().is_file() {
            println!("skipping: no bsdtar on this host");
            return;
        }
        let zip = root.join("update.zip");
        let status = Command::new(tar_exe())
            .args(["-a", "-cf"])
            .arg(&zip)
            .arg("-C")
            .arg(&pkg)
            .arg(".")
            .status()
            .unwrap();
        assert!(status.success(), "failed to build the fixture zip");

        let expected = hash_file(&mut fs::File::open(&zip).unwrap()).unwrap();
        let new_exe = stage_portable_update(&zip, &install, expected).expect("swap");
        assert_eq!(fs::read(&new_exe).unwrap(), b"new app");
        assert_eq!(fs::read(install.join("macdesk_trayhook.dll")).unwrap(), b"new hook");
        assert_eq!(fs::read(install.join(".macdesk-backup/macdesk_trayhook.dll")).unwrap(), b"old hook");
        assert_eq!(
            fs::read(install.join("macdesk-guard.exe")).unwrap(),
            b"new guard"
        );
        assert_eq!(fs::read(install.join("readme.txt")).unwrap(), b"notes");
        assert_eq!(
            fs::read(install.join(".macdesk-backup").join("macdesk.exe")).unwrap(),
            b"old app"
        );
        assert!(!zip.exists(), "the downloaded package must be removed");
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn source_and_cargo_output_folders_are_never_replaced() {
        let root =
            std::env::temp_dir().join(format!("macdesk-update-guard-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dev = root.join("macdesk").join("target").join("release");
        fs::create_dir_all(&dev).unwrap();
        fs::write(dev.join("macdesk.exe"), b"x").unwrap();
        fs::write(dev.join("macdesk-guard.exe"), b"x").unwrap();
        assert!(can_replace_install_dir(&dev).is_err());

        let src = root.join("macdesk");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("macdesk.exe"), b"x").unwrap();
        fs::write(src.join("macdesk-guard.exe"), b"x").unwrap();
        fs::write(src.join("Cargo.toml"), b"[workspace]").unwrap();
        assert!(can_replace_install_dir(&src).is_err());

        let portable = root.join("MacDesk-1.7.4-x64-Portable");
        fs::create_dir_all(&portable).unwrap();
        fs::write(portable.join("macdesk.exe"), b"x").unwrap();
        assert!(
            can_replace_install_dir(&portable).is_err(),
            "missing guard binary"
        );
        fs::write(portable.join("macdesk-guard.exe"), b"x").unwrap();
        assert!(can_replace_install_dir(&portable).is_ok());
        fs::write(portable.join(".cargo-lock"), b"").unwrap();
        assert!(can_replace_install_dir(&portable).is_err());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn mirror_applies_only_to_github_urls() {
        assert_eq!(
            apply_mirror(
                "https://github.com/ibi6/macdesk/releases/latest",
                "https://gh-proxy.com"
            ),
            "https://gh-proxy.com/https://github.com/ibi6/macdesk/releases/latest"
        );
        assert_eq!(
            apply_mirror("https://example.com/file.exe", "https://gh-proxy.com"),
            "https://example.com/file.exe"
        );
    }
}
