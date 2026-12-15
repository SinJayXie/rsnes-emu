//! ROM 浏览器数据层：扫描 rom/ 目录、最近玩过记录（recent.json）、收藏（favorites.json）。

use std::path::{Path, PathBuf};
use std::time::SystemTime;

/// ROM 目录（工作目录下）。
pub const ROM_DIR: &str = "rom";
/// 最近玩过记录文件。
pub const RECENT_FILE: &str = "recent.json";
/// 收藏记录文件。
pub const FAVORITES_FILE: &str = "favorites.json";
/// 最近记录上限。
pub const RECENT_MAX: usize = 10;

/// 扫描到的单个 ROM 条目。
#[derive(Clone, Debug)]
pub struct RomEntry {
    pub path: PathBuf,
    pub name: String,
    pub size_label: String,
    pub size: u64,
    pub mtime: Option<SystemTime>,
    pub mapper_label: String,
}

impl RomEntry {
    /// 是否无法识别（iNES 头部解析失败）。
    pub fn unknown(&self) -> bool {
        self.mapper_label == "无法识别"
    }
}

/// 最近玩过条目。
#[derive(Clone, Debug, PartialEq)]
pub struct RecentEntry {
    pub path: String,
}

/// 扫描 rom/ 目录下的 .nes/.fds 文件；目录不存在返回 None。
pub fn scan_rom_dir(dir: &Path) -> Option<Vec<RomEntry>> {
    let rd = std::fs::read_dir(dir).ok()?;
    let mut entries: Vec<(PathBuf, String)> = rd
        .filter_map(|e| e.ok())
        .map(|e| e.path())
        .filter(|p| {
            p.extension()
                .map(|x| {
                    let x = x.to_string_lossy().to_lowercase();
                    x == "nes" || x == "fds"
                })
                .unwrap_or(false)
        })
        .map(|p| {
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
            (p, name)
        })
        .collect();
    entries.sort_by(|a, b| a.1.to_lowercase().cmp(&b.1.to_lowercase()));
    Some(entries.into_iter().map(|(path, _)| describe(&path)).collect())
}

/// 由路径构造条目（读元数据与文件头）。
pub fn describe(path: &Path) -> RomEntry {
    let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let (size, mtime) = match std::fs::metadata(path) {
        Ok(m) => (m.len(), m.modified().ok()),
        Err(_) => (0, None),
    };
    RomEntry {
        size_label: size_label(size),
        size,
        mtime,
        mapper_label: rom_mapper_label(path, &name),
        name,
        path: path.to_path_buf(),
    }
}

/// 显示名：去掉扩展名。
pub fn display_name(name: &str) -> String {
    match name.rfind('.') {
        Some(i) if i > 0 => name[..i].to_string(),
        _ => name.to_string(),
    }
}

/// 文件大小人类可读（KB/MB）。
fn size_label(n: u64) -> String {
    if n >= 1024 * 1024 {
        format!("{:.1} MB", n as f64 / (1024.0 * 1024.0))
    } else {
        format!("{:.0} KB", n as f64 / 1024.0)
    }
}

/// 读取文件头判定 mapper：FDS → "FDS"；iNES → mapper 名；失败 → 无法识别。
fn rom_mapper_label(path: &Path, name: &str) -> String {
    if name.to_lowercase().ends_with(".fds") {
        return "FDS".into();
    }
    let mut head = [0u8; 16];
    let Ok(mut f) = std::fs::File::open(path) else {
        return "无法识别".into();
    };
    use std::io::Read;
    if f.read_exact(&mut head).is_err() {
        return "无法识别".into();
    }
    match rsnes_core::cartridge::parse_ines(&head) {
        Ok(img) => mapper_name(img.mapper),
        Err(_) => "无法识别".into(),
    }
}

/// 常见 mapper 名称表。
pub fn mapper_name(mapper: u16) -> String {
    let name = match mapper {
        0 => "NROM",
        1 => "MMC1",
        2 => "UxROM",
        3 => "CNROM",
        4 => "MMC3",
        5 => "MMC5",
        7 => "AxROM",
        9 => "MMC2",
        10 => "MMC4",
        11 => "ColorDreams",
        66 => "GxROM",
        71 => "Camerica",
        79 => "Nina-03",
        94 => "Senjou",
        113 => "HES",
        155 => "MMC1A",
        180 => "PxROM",
        206 => "MIMIC",
        _ => return format!("Mapper {mapper}"),
    };
    format!("{name} ({mapper})")
}

/// 读取 recent.json（JSON 字符串数组，仅存路径）。
pub fn load_recent() -> Vec<RecentEntry> {
    let Ok(text) = std::fs::read_to_string(RECENT_FILE) else {
        return Vec::new();
    };
    parse_recent_json(&text)
        .into_iter()
        .take(RECENT_MAX)
        .map(|path| RecentEntry { path })
        .collect()
}

/// 极简 JSON 字符串数组解析：["a", "b"]（不支持嵌套；路径内不含引号/反斜杠转义场景已用正斜杠写盘）。
fn parse_recent_json(text: &str) -> Vec<String> {
    let t = text.trim();
    let Some(inner) = t.strip_prefix('[').and_then(|t| t.strip_suffix(']')) else {
        return Vec::new();
    };
    let mut out = Vec::new();
    // split('"') 的奇数索引段是字符串体。
    for (i, seg) in inner.split('"').enumerate() {
        if i % 2 == 1 && !seg.is_empty() {
            out.push(seg.replace("\\/", "/"));
        }
    }
    out
}

/// 记录一次游玩：去重置顶、截断到 10 条并写盘；返回最新列表。
pub fn push_recent(path: &Path) -> Vec<RecentEntry> {
    let path_str = path.to_string_lossy().replace('\\', "/");
    let mut list: Vec<String> = parse_recent_json(
        &std::fs::read_to_string(RECENT_FILE).unwrap_or_else(|_| "[]".into()),
    );
    list.retain(|p| p != &path_str);
    list.insert(0, path_str);
    list.truncate(RECENT_MAX);
    let json: Vec<String> = list.iter().map(|p| format!("\"{}\"", p)).collect();
    let _ = std::fs::write(RECENT_FILE, format!("[{}]", json.join(", ")));
    list.into_iter().map(|path| RecentEntry { path }).collect()
}

/// 过滤掉磁盘上已不存在的最近记录。
pub fn recent_existing(list: &[RecentEntry]) -> Vec<RecentEntry> {
    list.iter().filter(|e| Path::new(&e.path).exists()).cloned().collect()
}

/// 读取收藏列表（路径字符串，正斜杠）。
pub fn load_favorites() -> Vec<String> {
    read_list(FAVORITES_FILE)
}

/// 收藏/取消收藏；返回更新后的列表。
pub fn toggle_favorite(path: &Path, current: &[String]) -> Vec<String> {
    let key = path.to_string_lossy().replace('\\', "/");
    let mut list = current.to_vec();
    if let Some(i) = list.iter().position(|p| p == &key) {
        list.remove(i);
    } else {
        list.push(key);
        list.sort_by_key(|p| p.to_lowercase());
    }
    write_list(FAVORITES_FILE, &list);
    list
}

/// 读取 JSON 字符串数组文件。
fn read_list(file: &str) -> Vec<String> {
    std::fs::read_to_string(file).map(|t| parse_recent_json(&t)).unwrap_or_default()
}

/// 写入 JSON 字符串数组文件。
fn write_list(file: &str, list: &[String]) {
    let json: Vec<String> = list.iter().map(|p| format!("\"{p}\"")).collect();
    let _ = std::fs::write(file, format!("[{}]", json.join(", ")));
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mapper_names() {
        assert_eq!(mapper_name(0), "NROM (0)");
        assert_eq!(mapper_name(1), "MMC1 (1)");
        assert_eq!(mapper_name(999), "Mapper 999");
    }

    #[test]
    fn recent_json_roundtrip() {
        let parsed = parse_recent_json("[\"d:/rom/a.nes\", \"d:/rom/b.fds\"]");
        assert_eq!(parsed, vec!["d:/rom/a.nes", "d:/rom/b.fds"]);
        assert!(parse_recent_json("not json").is_empty());
        assert!(parse_recent_json("[]").is_empty());
    }

    #[test]
    fn scan_missing_dir() {
        assert!(scan_rom_dir(Path::new("Z:/no/such/dir")).is_none());
    }
}
