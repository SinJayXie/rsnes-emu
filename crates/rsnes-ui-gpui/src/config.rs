//! 应用设置（config.json）：音量、视频缩放模式、P1/P2 按键映射。
//! 手写极简 JSON（扁平 key，与 recent.json 同风格），不引依赖。

use std::path::Path;

use rsnes_core::Button;

pub const CONFIG_FILE: &str = "config.json";

/// 视频缩放模式。
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default)]
pub enum FitMode {
    /// 适应窗口（保持比例）。
    #[default]
    Contain,
    /// 拉伸填满。
    Fill,
    /// 整数倍缩放（无锯齿失真，留黑边）。
    Integer,
}

impl FitMode {
    pub fn label(self) -> &'static str {
        match self {
            FitMode::Contain => "适应窗口",
            FitMode::Fill => "拉伸填满",
            FitMode::Integer => "整数倍缩放",
        }
    }

    fn tag(self) -> &'static str {
        match self {
            FitMode::Contain => "contain",
            FitMode::Fill => "fill",
            FitMode::Integer => "integer",
        }
    }

    fn from_tag(s: &str) -> Self {
        match s {
            "fill" => FitMode::Fill,
            "integer" => FitMode::Integer,
            _ => FitMode::Contain,
        }
    }
}

/// 单个玩家的按键映射（gpui keystroke key 名）。
#[derive(Clone, Debug, PartialEq)]
pub struct PlayerKeys {
    pub a: String,
    pub b: String,
    pub start: String,
    pub select: String,
    pub up: String,
    pub down: String,
    pub left: String,
    pub right: String,
}

impl Default for PlayerKeys {
    fn default() -> Self {
        Self::p1_default()
    }
}

impl PlayerKeys {
    /// P1 默认：左手 WASD 区 + 右手 Z/X，方向键移动。
    pub fn p1_default() -> Self {
        Self {
            a: "z".into(),
            b: "x".into(),
            start: "enter".into(),
            select: "shift".into(),
            up: "up".into(),
            down: "down".into(),
            left: "left".into(),
            right: "right".into(),
        }
    }

    /// P2 默认：IJKL 移动 + N/M 动作 + O/P 开始选择（与 P1 完全不冲突）。
    pub fn p2_default() -> Self {
        Self {
            a: "n".into(),
            b: "m".into(),
            start: "o".into(),
            select: "p".into(),
            up: "i".into(),
            down: "k".into(),
            left: "j".into(),
            right: "l".into(),
        }
    }

    pub fn get(&self, b: Button) -> &str {
        match b {
            Button::A => &self.a,
            Button::B => &self.b,
            Button::Start => &self.start,
            Button::Select => &self.select,
            Button::Up => &self.up,
            Button::Down => &self.down,
            Button::Left => &self.left,
            Button::Right => &self.right,
        }
    }

    fn set(&mut self, b: Button, key: String) {
        match b {
            Button::A => self.a = key,
            Button::B => self.b = key,
            Button::Start => self.start = key,
            Button::Select => self.select = key,
            Button::Up => self.up = key,
            Button::Down => self.down = key,
            Button::Left => self.left = key,
            Button::Right => self.right = key,
        }
    }
}

/// 应用配置。
#[derive(Clone, Debug, PartialEq)]
pub struct Config {
    /// 音量 0.0-1.0。
    pub volume: f32,
    pub fit: FitMode,
    pub p1: PlayerKeys,
    pub p2: PlayerKeys,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            volume: 1.0,
            fit: FitMode::default(),
            p1: PlayerKeys::p1_default(),
            p2: PlayerKeys::p2_default(),
        }
    }
}

/// 读取 config.json；缺失/损坏字段回退默认值。
pub fn load() -> Config {
    let Ok(text) = std::fs::read_to_string(CONFIG_FILE) else {
        return Config::default();
    };
    let mut cfg = parse_config(&text);
    // 兼容旧版配置：P2 曾与 P1 使用相同默认键，导致双人不可用。检测到冲突则重置 P2。
    if players_conflict(&cfg) {
        cfg.p2 = PlayerKeys::p2_default();
    }
    cfg
}

/// 两名玩家是否存在重复按键。
pub fn players_conflict(cfg: &Config) -> bool {
    all_buttons().iter().any(|b| {
        let k = cfg.p1.get(*b);
        !k.is_empty() && all_buttons().iter().any(|b2| cfg.p2.get(*b2) == k)
    })
}

/// 写盘 config.json。
pub fn save(cfg: &Config) {
    let p = &cfg.p1;
    let q = &cfg.p2;
    let text = format!(
        "{{\n  \"volume\": {},\n  \"fit\": \"{}\",\n  \"p1_a\": \"{}\", \"p1_b\": \"{}\", \"p1_start\": \"{}\", \"p1_select\": \"{}\",\n  \"p1_up\": \"{}\", \"p1_down\": \"{}\", \"p1_left\": \"{}\", \"p1_right\": \"{}\",\n  \"p2_a\": \"{}\", \"p2_b\": \"{}\", \"p2_start\": \"{}\", \"p2_select\": \"{}\",\n  \"p2_up\": \"{}\", \"p2_down\": \"{}\", \"p2_left\": \"{}\", \"p2_right\": \"{}\"\n}}",
        (cfg.volume * 100.0).round() as i64,
        cfg.fit.tag(),
        p.a, p.b, p.start, p.select, p.up, p.down, p.left, p.right,
        q.a, q.b, q.start, q.select, q.up, q.down, q.left, q.right,
    );
    let _ = std::fs::write(CONFIG_FILE, text);
}

/// 读取 JSON 中 `"key": 数字` 的整数值。
fn json_int(text: &str, key: &str) -> Option<i64> {
    let pat = format!("\"{key}\"");
    let i = text.find(&pat)? + pat.len();
    let rest = text[i..].trim_start().strip_prefix(':')?.trim_start();
    let num: String = rest.chars().take_while(|c| c.is_ascii_digit() || *c == '-').collect();
    num.parse().ok()
}

/// 读取 JSON 中 `"key": "字符串"` 的值。
fn json_str(text: &str, key: &str) -> Option<String> {
    let pat = format!("\"{key}\"");
    let i = text.find(&pat)? + pat.len();
    let rest = text[i..].trim_start().strip_prefix(':')?.trim_start();
    let rest = rest.strip_prefix('"')?;
    let end = rest.find('"')?;
    Some(rest[..end].to_string())
}

fn parse_config(text: &str) -> Config {
    let mut cfg = Config::default();
    if let Some(v) = json_int(text, "volume") {
        cfg.volume = (v.clamp(0, 100) as f32) / 100.0;
    }
    if let Some(s) = json_str(text, "fit") {
        cfg.fit = FitMode::from_tag(&s);
    }
    for (prefix, keys) in [("p1", &mut cfg.p1), ("p2", &mut cfg.p2)] {
        for b in [
            Button::A,
            Button::B,
            Button::Start,
            Button::Select,
            Button::Up,
            Button::Down,
            Button::Left,
            Button::Right,
        ] {
            if let Some(k) = json_str(text, &format!("{prefix}_{}", button_tag(b))) {
                if !k.is_empty() {
                    keys.set(b, k);
                }
            }
        }
    }
    cfg
}

/// Button → 配置 key 后缀（小写名）。
fn button_tag(b: Button) -> &'static str {
    match b {
        Button::A => "a",
        Button::B => "b",
        Button::Start => "start",
        Button::Select => "select",
        Button::Up => "up",
        Button::Down => "down",
        Button::Left => "left",
        Button::Right => "right",
    }
}

/// Button → 中文标签。
pub fn button_label(b: Button) -> &'static str {
    match b {
        Button::A => "A",
        Button::B => "B",
        Button::Start => "Start",
        Button::Select => "Select",
        Button::Up => "上",
        Button::Down => "下",
        Button::Left => "左",
        Button::Right => "右",
    }
}

/// 遍历全部手柄按键。
pub fn all_buttons() -> [Button; 8] {
    [
        Button::A,
        Button::B,
        Button::Start,
        Button::Select,
        Button::Up,
        Button::Down,
        Button::Left,
        Button::Right,
    ]
}

/// 查询某 key 属于哪个玩家哪个按键（key→(player, button) 反查）。
pub fn key_owner(cfg: &Config, key: &str) -> Option<(u8, Button)> {
    for (player, keys) in [(0u8, &cfg.p1), (1u8, &cfg.p2)] {
        for b in all_buttons() {
            if keys.get(b) == key {
                return Some((player, b));
            }
        }
    }
    None
}

/// 读取玩家按键（显示用）。
pub fn player_keys(cfg: &Config, player: u8) -> &PlayerKeys {
    if player == 0 { &cfg.p1 } else { &cfg.p2 }
}

/// 设置玩家按键；若该键已被别的槽位占用则两者对调（保证双人不抢键）。
pub fn set_player_key(cfg: &mut Config, player: u8, b: Button, key: String) {
    let old = player_keys(cfg, player).get(b).to_string();
    if let Some((owner_p, owner_b)) = key_owner(cfg, &key) {
        if !(owner_p == player && owner_b == b) && !old.is_empty() {
            set_raw(cfg, owner_p, owner_b, old);
        }
    }
    set_raw(cfg, player, b, key);
}

fn set_raw(cfg: &mut Config, player: u8, b: Button, key: String) {
    if player == 0 {
        cfg.p1.set(b, key);
    } else {
        cfg.p2.set(b, key);
    }
}

/// 确认 config.json 存在与否（测试用）。
pub fn config_path() -> &'static Path {
    Path::new(CONFIG_FILE)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut cfg = Config::default();
        cfg.volume = 0.65;
        cfg.fit = FitMode::Integer;
        set_player_key(&mut cfg, 1, Button::A, "j".into());
        set_player_key(&mut cfg, 0, Button::Up, "w".into());
        save(&cfg);
        let loaded = load();
        assert!((loaded.volume - 0.65).abs() < 1e-6);
        assert_eq!(loaded.fit, FitMode::Integer);
        assert_eq!(player_keys(&loaded, 1).a, "j");
        assert_eq!(player_keys(&loaded, 0).up, "w");
        let _ = std::fs::remove_file(CONFIG_FILE); // 不污染仓库目录
    }

    #[test]
    fn parse_defaults_on_garbage() {
        let cfg = parse_config("not json at all");
        assert_eq!(cfg, Config::default());
        let cfg = parse_config("{\"volume\": 250}");
        assert!((cfg.volume - 1.0).abs() < 1e-6);
    }

    #[test]
    fn key_owner_lookup() {
        let cfg = Config::default();
        assert_eq!(key_owner(&cfg, "z"), Some((0, Button::A)));
        assert_eq!(key_owner(&cfg, "n"), Some((1, Button::A)));
        assert_eq!(key_owner(&cfg, "q"), None);
    }

    #[test]
    fn player_defaults_do_not_conflict() {
        let cfg = Config::default();
        assert!(!players_conflict(&cfg));
        // 每个默认键都能唯一归属到某一玩家
        for b in all_buttons() {
            let k = cfg.p1.get(b);
            assert_eq!(key_owner(&cfg, k), Some((0, b)));
            let k2 = cfg.p2.get(b);
            assert_eq!(key_owner(&cfg, k2), Some((1, b)));
        }
    }

    #[test]
    fn setting_key_swaps_owner() {
        let mut cfg = Config::default();
        // P2 想用 P1 的 A 键（z）：P1 的 A 得到 P2 原本的 A 键（n）
        set_player_key(&mut cfg, 1, Button::A, "z".into());
        assert_eq!(cfg.p2.a, "z");
        assert_eq!(cfg.p1.a, "n");
        assert!(!players_conflict(&cfg));
    }

    #[test]
    fn fit_mode_tags() {
        assert_eq!(FitMode::from_tag("fill"), FitMode::Fill);
        assert_eq!(FitMode::from_tag("???"), FitMode::Contain);
    }
}
