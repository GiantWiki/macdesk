use macdesk_core::config::DockBoxConfig;
use std::{fs, io::ErrorKind, path::Path};

fn valid_name(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or("")
        .trim_end()
        .to_ascii_uppercase();
    let device = matches!(
        stem.as_str(),
        "CON" | "AUX" | "NUL" | "PRN" | "CONIN$" | "CONOUT$"
    ) || ["COM", "LPT"].iter().any(|p| {
        stem.strip_prefix(p)
            .is_some_and(|n| n.chars().count() == 1 && "123456789¹²³".contains(n))
    });
    !device
        && !name.is_empty()
        && !name.ends_with('.')
        && name.chars().count() <= 20
        && !name
            .chars()
            .any(|c| c.is_control() || r#"<>:"/\|?*"#.contains(c))
}

pub fn create(
    root: Option<&Path>,
    name: &str,
    boxes: &[DockBoxConfig],
) -> Result<String, &'static str> {
    let name = name.trim();
    if !valid_name(name) {
        return Err("请输入 1 至 20 个字符的有效文件夹名称");
    }
    let root = root.ok_or("找不到文档目录，请选择已有文件夹")?;
    let dir = root.join(name);
    let path = dir.to_str().ok_or("目录路径无效，请选择已有文件夹")?;
    if boxes
        .iter()
        .any(|b| b.name.eq_ignore_ascii_case(name) || b.path.eq_ignore_ascii_case(path))
    {
        return Err("已有同名收纳盒，请换个名称");
    }
    fs::create_dir_all(root).map_err(|_| "无法创建收纳目录，请检查文档目录权限")?;
    fs::create_dir(&dir).map_err(|e| match e.kind() {
        ErrorKind::AlreadyExists => "目录已存在，请换个名字或选择已有文件夹",
        _ => "创建失败，请检查名称和文档目录权限",
    })?;
    Ok(path.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn names_stay_inside_documents() {
        for s in [
            "", ".", "..", "a.", "C:abc", "../a", "a\\b", "NUL.txt", "com1", "LPT²", "x*y", "a|b",
        ] {
            assert!(!valid_name(s), "{s}");
        }
        for s in ["截图", "项目 2", "2026.12", "素材🌙"] {
            assert!(valid_name(s));
        }
    }
}
