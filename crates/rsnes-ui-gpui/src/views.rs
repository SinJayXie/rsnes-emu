//! 主窗口视图：macOS 三段式布局（工具栏 / 分类侧栏 / 主内容区）。
//!
//! 视觉规范：深色扁平，无渐变无浮雕，仅用极淡分割线与 hover 高亮区分层级；
//! 主背景 #121212、侧栏 #202020、强调色 macOS 系统蓝 #007AFF。
//! 列表与网格均走 `uniform_list` 虚拟滚动，数千个 ROM 也只渲染可见行。

use std::cell::RefCell;
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;

use gpui::{
    actions, div, img, point, prelude::*, px, AnyElement, App, Bounds, ClickEvent, ClipboardItem,
    Context, ExternalPaths, FocusHandle, Focusable, FontWeight, ImageSource, KeyDownEvent,
    KeyUpEvent, MouseButton, ObjectFit, PathPromptOptions, Point, Render, RenderImage, Size,
    Stateful, UniformListDecoration, UniformListScrollHandle, Window,
};
use image::RgbaImage;
use rsnes_core::Button;

use crate::config::{self, Config, FitMode};
use crate::emu_thread::{EmuCommand, EmuWorker, Shared, FRAME_BYTES, SLOT_COUNT};
use crate::rom_browser::{self, RomEntry, ROM_DIR};

actions!(
    rsnes_ui_gpui,
    [OpenRom, TogglePause, QuitApp, SaveSlot, LoadSlot, SlotPrev, SlotNext, Reset, ToggleFullscreen]
);

/// 角标显示时长。
const BADGE_DURATION: Duration = Duration::from_secs(2);

// ---- 视觉规范（macOS 深色 + 扁平） ----
const BG_MAIN: u32 = 0x121212;
const BG_SIDEBAR: u32 = 0x202020;
const BG_TOOLBAR: u32 = 0x1a1a1a;
const BG_CARD: u32 = 0x1e1e1e;
const TEXT: u32 = 0xffffff;
const TEXT_SECONDARY: u32 = 0x9ca3af;
const ACCENT: u32 = 0x007aff;
const DIVIDER: u32 = 0x333333;
const HOVER: u32 = 0x2a2a2a;
/// 列表行高（点击区域舒适）。
const ROW_H: f32 = 48.0;
/// 网格卡片高度。
const CARD_H: f32 = 168.0;
const SIDEBAR_W: f32 = 220.0;

/// 侧栏「游戏库」分类。
#[derive(Clone, Copy, PartialEq, Eq)]
enum Nav {
    All,
    Recent,
    Favorites,
    Unknown,
}

impl Nav {
    fn title(self) -> &'static str {
        match self {
            Nav::All => "游戏库",
            Nav::Recent => "最近游玩",
            Nav::Favorites => "我的收藏",
            Nav::Unknown => "未识别 ROM",
        }
    }

    fn icon(self) -> &'static str {
        match self {
            Nav::All => "grid",
            Nav::Recent => "clock",
            Nav::Favorites => "star",
            Nav::Unknown => "alert",
        }
    }
}

/// 主内容区展示形态。
#[derive(Clone, Copy, PartialEq, Eq)]
enum ViewMode {
    List,
    Grid,
}

/// 排序方式。
#[derive(Clone, Copy, PartialEq, Eq)]
enum SortBy {
    Name,
    Size,
    Time,
}

impl SortBy {
    fn next(self) -> Self {
        match self {
            SortBy::Name => SortBy::Size,
            SortBy::Size => SortBy::Time,
            SortBy::Time => SortBy::Name,
        }
    }

    fn label(self) -> &'static str {
        match self {
            SortBy::Name => "名称",
            SortBy::Size => "大小",
            SortBy::Time => "时间",
        }
    }
}

/// 游戏库中的一行（列表/网格共用）。
#[derive(Clone)]
struct LibRow {
    title: String,
    meta: String,
    path: PathBuf,
    size: u64,
    mtime: Option<std::time::SystemTime>,
    unknown: bool,
    favorite: bool,
}

/// 滚动条拖动状态。
#[derive(Clone)]
struct ScrollDragState {
    /// 按下时的鼠标 y（窗口坐标）。
    start_y: f32,
    /// 按下时的滚动偏移。
    start_offset: f32,
    max_scroll: f32,
    /// 滑块可移动距离（轨道高 - 滑块高）。
    travel: f32,
    handle: UniformListScrollHandle,
}

/// 右键菜单状态（窗口坐标）。
struct ContextMenuState {
    path: PathBuf,
    title: String,
    favorite: bool,
    pos: Point<gpui::Pixels>,
}

/// 主窗口：持有 worker 控制句柄与最近一帧纹理。
pub struct EmuWindow {
    worker: EmuWorker,
    focus_handle: FocusHandle,
    image: Option<Arc<RenderImage>>,
    error: Option<String>,
    paused: bool,
    fast_forward: bool,
    /// 当前存档槽（1..=10，F5/F8 快捷存取用）。
    slot: u8,
    /// 存档管理弹窗是否打开。
    save_dialog_open: bool,
    /// 当前正在显示的角标文字（poll_frames 维护，过期置 None）。
    badge_display: Option<String>,
    /// worker 侧是否有 ROM（决定暂停菜单/列表切换）。
    has_rom: bool,
    /// 当前加载的 ROM 路径（列表页展示、存档槽探测）。
    cur_rom: Option<PathBuf>,
    /// rom/ 目录扫描结果。
    rom_list: Vec<RomEntry>,
    /// 最近玩过（加载 ROM 时更新）。
    recent: Vec<rom_browser::RecentEntry>,
    /// 收藏（favorites.json）。
    favorites: Vec<String>,
    /// 应用设置（音量/缩放/按键映射）。
    config: Config,
    /// 设置浮层是否打开。
    settings_open: bool,
    /// 按键捕获中：等待下一个按键的 (玩家, 按键)。
    capture: Option<(u8, Button)>,
    /// 设置页当前编辑的玩家（0/1）。
    settings_player: u8,
    /// 侧栏分类。
    nav: Nav,
    /// 列表 / 网格视图。
    view_mode: ViewMode,
    /// 排序方式。
    sort: SortBy,
    /// 搜索关键字。
    search: String,
    /// 搜索框是否聚焦（聚焦时按键输入到搜索框）。
    search_focus: bool,
    /// 右键菜单。
    context_menu: Option<ContextMenuState>,
    /// 列表 / 网格滚动句柄（自定义滚动条用）。
    list_scroll: UniformListScrollHandle,
    grid_scroll: UniformListScrollHandle,
    /// 滚动条拖动状态（拖动中铺全窗口捕获层，鼠标移出滚动条也能继续拖）。
    scroll_drag: Rc<RefCell<Option<ScrollDragState>>>,
}

impl EmuWindow {
    pub fn new(worker: EmuWorker, cx: &mut Context<Self>) -> Self {
        let config = config::load();
        let _ = worker.tx.send(EmuCommand::SetVolume(config.volume));
        Self {
            worker,
            focus_handle: cx.focus_handle(),
            image: None,
            error: None,
            paused: false,
            fast_forward: false,
            slot: 1,
            save_dialog_open: false,
            badge_display: None,
            has_rom: false,
            cur_rom: None,
            rom_list: rom_browser::scan_rom_dir(Path::new(ROM_DIR)).unwrap_or_default(),
            recent: rom_browser::load_recent(),
            favorites: rom_browser::load_favorites(),
            config,
            settings_open: false,
            capture: None,
            settings_player: 0,
            nav: Nav::All,
            view_mode: ViewMode::List,
            sort: SortBy::Name,
            search: String::new(),
            search_focus: false,
            context_menu: None,
            list_scroll: UniformListScrollHandle::new(),
            grid_scroll: UniformListScrollHandle::new(),
            scroll_drag: Rc::new(RefCell::new(None)),
        }
    }

    // ---- 动作处理 ----

    fn open_rom(&mut self, _: &OpenRom, _: &mut Window, cx: &mut Context<Self>) {
        let rx = cx.prompt_for_paths(PathPromptOptions {
            files: true,
            directories: false,
            multiple: false,
            prompt: None,
        });
        cx.spawn(async move |this, cx| {
            let picked = match rx.await {
                Ok(Ok(Some(paths))) => paths.into_iter().next(),
                _ => None,
            };
            let Some(path) = picked else { return };
            this.update(cx, |this, cx| this.load_rom_path(path, cx)).ok();
        })
        .detach();
    }

    /// 从路径加载 ROM：读文件 → 记录 recent → 发给 worker。
    fn load_rom_path(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        match std::fs::read(&path) {
            Ok(bytes) => {
                self.recent = rom_browser::push_recent(&path);
                let _ = self.worker.tx.send(EmuCommand::LoadRom {
                    data: bytes,
                    path: Some(path.clone()),
                });
                self.image = None;
                self.error = None;
                self.paused = false;
                self.search_focus = false;
                self.cur_rom = Some(path);
                cx.notify();
            }
            Err(e) => {
                self.error = Some(format!("读取失败: {e}"));
                cx.notify();
            }
        }
    }

    /// 返回游戏库（卸载当前 ROM）。
    fn back_to_list(&mut self, _: &mut Window, cx: &mut Context<Self>) {
        let _ = self.worker.tx.send(EmuCommand::UnloadRom);
        self.image = None;
        self.paused = false;
        self.fast_forward = false;
        self.save_dialog_open = false;
        self.cur_rom = None;
        self.rom_list = rom_browser::scan_rom_dir(Path::new(ROM_DIR)).unwrap_or_default();
        cx.notify();
    }

    fn toggle_pause(&mut self, _: &TogglePause, _: &mut Window, cx: &mut Context<Self>) {
        if !self.has_rom {
            return;
        }
        self.paused = !self.paused;
        let _ = self.worker.tx.send(EmuCommand::Pause(self.paused));
        cx.notify();
    }

    fn quit(&mut self, _: &QuitApp, _: &mut Window, cx: &mut Context<Self>) {
        let _ = self.worker.tx.send(EmuCommand::Quit);
        cx.quit();
    }

    fn game_key_down(&mut self, e: &KeyDownEvent, _: &mut Window, cx: &mut Context<Self>) {
        let key = e.keystroke.key.as_str();
        let ctrl = e.keystroke.modifiers.control || e.keystroke.modifiers.platform;

        // 搜索框聚焦：文字输入 / 退格 / Esc 退出。
        if self.search_focus && !self.settings_open {
            match key {
                "escape" => {
                    self.search_focus = false;
                    self.search.clear();
                    cx.notify();
                    return;
                }
                "backspace" => {
                    self.search.pop();
                    cx.notify();
                    return;
                }
                "enter" => {
                    self.search_focus = false;
                    cx.notify();
                    return;
                }
                _ => {}
            }
            if !ctrl {
                if let Some(ch) = &e.keystroke.key_char {
                    if !ch.is_empty() {
                        self.search.push_str(ch);
                        cx.notify();
                        return;
                    }
                }
            }
        }
        if ctrl && key == "f" {
            self.search_focus = true;
            cx.notify();
            return;
        }
        // 按键捕获（设置页「按任意键」）：吞掉一切按键。
        if let Some((player, b)) = self.capture {
            self.capture = None;
            config::set_player_key(&mut self.config, player, b, key.to_string());
            config::save(&self.config);
            cx.notify();
            return;
        }
        if key == "tab" {
            let _ = self.worker.tx.send(EmuCommand::FastForward(true));
            return;
        }
        if key == "f12" {
            let _ = self.worker.tx.send(EmuCommand::TakeScreenshot);
            return;
        }
        if key == "escape" {
            // Esc 层级：存档弹窗 → 右键菜单 → 设置 → 暂停切换。
            if self.save_dialog_open {
                self.save_dialog_open = false;
                cx.notify();
                return;
            }
            if self.context_menu.take().is_some() {
                cx.notify();
                return;
            }
            if self.settings_open {
                self.settings_open = false;
                self.capture = None;
                cx.notify();
                return;
            }
            if self.has_rom {
                self.paused = !self.paused;
                let _ = self.worker.tx.send(EmuCommand::Pause(self.paused));
                cx.notify();
            }
            return;
        }
        // 设置浮层打开时不向模拟器发按键。
        if self.settings_open {
            return;
        }
        // 带修饰键的组合交给全局快捷键，避免 Ctrl+O 之类误触手柄键。
        if ctrl || e.keystroke.modifiers.alt {
            return;
        }
        if let Some((player, b)) = config::key_owner(&self.config, key) {
            let _ = self.worker.tx.send(EmuCommand::SetButton(player, b, true));
        }
    }

    fn game_key_up(&mut self, e: &KeyUpEvent, _: &mut Window, _: &mut Context<Self>) {
        if e.keystroke.key == "tab" {
            let _ = self.worker.tx.send(EmuCommand::FastForward(self.fast_forward));
            return;
        }
        if self.settings_open || self.capture.is_some() || self.search_focus {
            return;
        }
        if e.keystroke.modifiers.control
            || e.keystroke.modifiers.platform
            || e.keystroke.modifiers.alt
        {
            return;
        }
        if let Some((player, b)) = config::key_owner(&self.config, &e.keystroke.key) {
            let _ = self.worker.tx.send(EmuCommand::SetButton(player, b, false));
        }
    }

    fn reset(&mut self, _: &Reset, _: &mut Window, _: &mut Context<Self>) {
        let _ = self.worker.tx.send(EmuCommand::Reset);
    }

    fn toggle_fullscreen(
        &mut self,
        _: &ToggleFullscreen,
        window: &mut Window,
        _: &mut Context<Self>,
    ) {
        window.toggle_fullscreen();
    }

    fn save_slot(&mut self, _: &SaveSlot, _: &mut Window, _: &mut Context<Self>) {
        let _ = self.worker.tx.send(EmuCommand::SaveState { slot: self.slot });
    }

    fn load_slot(&mut self, _: &LoadSlot, _: &mut Window, _: &mut Context<Self>) {
        let _ = self.worker.tx.send(EmuCommand::LoadState { slot: self.slot });
    }

    fn slot_prev(&mut self, _: &SlotPrev, _: &mut Window, cx: &mut Context<Self>) {
        self.slot = if self.slot <= 1 { SLOT_COUNT } else { self.slot - 1 };
        self.show_slot_badge();
        cx.notify();
    }

    fn slot_next(&mut self, _: &SlotNext, _: &mut Window, cx: &mut Context<Self>) {
        self.slot = if self.slot >= SLOT_COUNT { 1 } else { self.slot + 1 };
        self.show_slot_badge();
        cx.notify();
    }

    /// 槽位切换角标（写入 shared，与 worker 结果提示共用一条通道）。
    fn show_slot_badge(&self) {
        if let Ok(mut s) = self.worker.shared.lock() {
            s.set_badge(format!("存档槽 {}/{}", self.slot, SLOT_COUNT));
        }
    }

    // ---- 数据组装 ----

    /// 当前分类 + 搜索 + 排序后的行集合。
    fn library_rows(&self) -> Vec<LibRow> {
        let q = self.search.trim().to_lowercase();
        let hit = |name: &str| q.is_empty() || name.to_lowercase().contains(&q);
        let fav = |p: &Path| self.favorites.iter().any(|f| Path::new(f) == p);
        let mut rows: Vec<LibRow> = Vec::new();

        match self.nav {
            Nav::Recent => {
                for r in rom_browser::recent_existing(&self.recent) {
                    let path = PathBuf::from(&r.path);
                    let e = self.entry_for(&path);
                    let title = rom_browser::display_name(&e.name);
                    if hit(&title) {
                        rows.push(LibRow {
                            favorite: fav(&path),
                            unknown: e.unknown(),
                            meta: format!("{} · {}", e.mapper_label, e.size_label),
                            size: e.size,
                            mtime: e.mtime,
                            title,
                            path,
                        });
                    }
                }
            }
            Nav::Favorites => {
                for p in &self.favorites {
                    let path = PathBuf::from(p);
                    if !path.exists() {
                        continue;
                    }
                    let e = self.entry_for(&path);
                    let title = rom_browser::display_name(&e.name);
                    if hit(&title) {
                        rows.push(LibRow {
                            favorite: true,
                            unknown: e.unknown(),
                            meta: format!("{} · {}", e.mapper_label, e.size_label),
                            size: e.size,
                            mtime: e.mtime,
                            title,
                            path,
                        });
                    }
                }
                sort_rows(&mut rows, self.sort);
            }
            Nav::All | Nav::Unknown => {
                for e in &self.rom_list {
                    if self.nav == Nav::Unknown && !e.unknown() {
                        continue;
                    }
                    let title = rom_browser::display_name(&e.name);
                    if !hit(&title) {
                        continue;
                    }
                    rows.push(LibRow {
                        favorite: fav(&e.path),
                        unknown: e.unknown(),
                        meta: format!("{} · {}", e.mapper_label, e.size_label),
                        size: e.size,
                        mtime: e.mtime,
                        title,
                        path: e.path.clone(),
                    });
                }
                sort_rows(&mut rows, self.sort);
            }
        }
        rows
    }

    /// 已扫描条目查表，找不到则读盘（最近/收藏可能在 rom/ 之外）。
    fn entry_for(&self, path: &Path) -> RomEntry {
        self.rom_list
            .iter()
            .find(|e| e.path == path)
            .cloned()
            .unwrap_or_else(|| rom_browser::describe(path))
    }

    fn nav_count(&self, nav: Nav) -> usize {
        match nav {
            Nav::All => self.rom_list.len(),
            Nav::Recent => rom_browser::recent_existing(&self.recent).len(),
            Nav::Favorites => self.favorites.iter().filter(|p| Path::new(p).exists()).count(),
            Nav::Unknown => self.rom_list.iter().filter(|e| e.unknown()).count(),
        }
    }

    fn toggle_favorite(&mut self, path: &Path, cx: &mut Context<Self>) {
        self.favorites = rom_browser::toggle_favorite(path, &self.favorites);
        cx.notify();
    }

    /// 存档文件路径（`<rom>.stateN`，即按游戏区分）。
    fn state_path(&self, slot: u8) -> Option<PathBuf> {
        self.cur_rom
            .as_ref()
            .map(|p| p.with_extension(format!("state{slot}")))
    }

    /// 存档文件信息：字节数 + 距今时间描述。
    fn state_meta(&self, slot: u8) -> Option<(u64, String)> {
        let p = self.state_path(slot)?;
        let meta = std::fs::metadata(&p).ok()?;
        let age = meta
            .modified()
            .ok()
            .and_then(|t| t.elapsed().ok())
            .map(|d| {
                let s = d.as_secs();
                match s {
                    0..=59 => "刚刚".to_string(),
                    60..=3599 => format!("{} 分钟前", s / 60),
                    3600..=86399 => format!("{} 小时前", s / 3600),
                    _ => format!("{} 天前", s / 86400),
                }
            })
            .unwrap_or_else(|| "未知时间".into());
        Some((meta.len(), age))
    }

    /// 写一条 2 秒角标提示。
    fn set_toast(&self, text: impl Into<String>) {
        if let Ok(mut s) = self.worker.shared.lock() {
            s.set_badge(text);
        }
    }

    /// 拖拽导入：把 .nes/.fds 复制进 rom/（同名已存在则复用），扫描后提示。
    fn import_paths(&mut self, paths: Vec<PathBuf>, cx: &mut Context<Self>) {
        let dir = Path::new(ROM_DIR);
        let _ = std::fs::create_dir_all(dir);
        let mut sources: Vec<PathBuf> = Vec::new();
        for p in paths {
            if p.is_dir() {
                collect_roms(&p, &mut sources);
            } else if is_rom_file(&p) {
                sources.push(p);
            }
        }
        if sources.is_empty() {
            self.set_toast("没有可导入的 .nes / .fds 文件");
            cx.notify();
            return;
        }
        let single = sources.len() == 1;
        let mut added = 0usize;
        let mut reused = 0usize;
        let mut first: Option<PathBuf> = None;
        for src in sources {
            let dst = if src.parent() == Some(dir) {
                src.clone()
            } else {
                let Some(name) = src.file_name() else { continue };
                let dst = dir.join(name);
                if !dst.exists() && std::fs::copy(&src, &dst).is_ok() {
                    added += 1;
                } else {
                    reused += 1;
                }
                dst
            };
            first.get_or_insert(dst);
        }
        self.rom_list = rom_browser::scan_rom_dir(dir).unwrap_or_default();
        let tail = if reused > 0 { format!("（{reused} 个已存在）") } else { String::new() };
        self.set_toast(format!("已导入 {added} 个游戏{tail}"));
        // 只拖入一个文件时直接开始游戏。
        match (single, first) {
            (true, Some(p)) => self.load_rom_path(p, cx),
            _ => cx.notify(),
        }
    }

    /// 打开右键菜单。
    fn open_context_menu(&mut self, path: PathBuf, pos: Point<gpui::Pixels>, cx: &mut Context<Self>) {
        let name = path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
        let favorite = self.favorites.iter().any(|f| Path::new(f) == path);
        self.context_menu = Some(ContextMenuState {
            title: rom_browser::display_name(&name),
            favorite,
            pos,
            path,
        });
        cx.notify();
    }

    fn window_title(&self) -> String {
        if self.settings_open {
            return "设置".into();
        }
        if self.image.is_some() {
            return self
                .cur_rom
                .as_ref()
                .and_then(|p| p.file_name())
                .map(|n| rom_browser::display_name(&n.to_string_lossy()))
                .unwrap_or_else(|| "正在游戏".into());
        }
        self.nav.title().into()
    }

    // ---- 通用小部件 ----

    /// 侧栏行（不含点击，调用方补 on_click）。
    fn side_row(&self, id: &'static str, icon: &str, label: &str, trailing: String, active: bool) -> Stateful<gpui::Div> {
        div()
            .id(id)
            .h(px(28.0))
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .rounded(px(6.0))
            .cursor_pointer()
            .when(active, |s| s.bg(gpui::rgb(ACCENT)).text_color(gpui::rgb(TEXT)))
            .when(!active, |s| {
                s.text_color(gpui::rgb(0xd6d8dc)).hover(|s| s.bg(gpui::rgb(HOVER)))
            })
            .child(
                div()
                    .w(px(16.0))
                    .flex()
                    .items_center()
                    .justify_center()
                    .child(crate::icons::icon(
                        icon,
                        14.0,
                    )
                    .text_color(if active {
                        gpui::rgb(TEXT)
                    } else {
                        gpui::rgb(TEXT_SECONDARY)
                    })),
            )
            .child(
                div()
                    .flex_1()
                    .text_size(px(13.0))
                    .text_ellipsis()
                    .child(label.to_string()),
            )
            .child(
                div()
                    .text_size(px(11.0))
                    .when(active, |s| s.text_color(gpui::rgba(0xffffffb3)))
                    .when(!active, |s| s.text_color(gpui::rgb(TEXT_SECONDARY)))
                    .child(trailing),
            )
    }

    /// 侧栏分组标题。
    fn side_group(&self, label: &str) -> gpui::Div {
        div()
            .px_2()
            .pt_3()
            .pb_1()
            .text_size(px(11.0))
            .text_color(gpui::rgb(TEXT_SECONDARY))
            .child(label.to_string())
    }

    /// 工具栏图标按钮（不含点击）。
    fn icon_btn(&self, id: &'static str, name: &str, active: bool) -> Stateful<gpui::Div> {
        div()
            .id(id)
            .w(px(28.0))
            .h(px(28.0))
            .flex()
            .items_center()
            .justify_center()
            .rounded(px(6.0))
            .cursor_pointer()
            .when(active, |s| s.bg(gpui::rgba(0xffffff1f)))
            .when(!active, |s| s.hover(|s| s.bg(gpui::rgb(HOVER))))
            .child(crate::icons::icon(name, 15.0).text_color(if active {
                gpui::rgb(TEXT)
            } else {
                gpui::rgb(0xd6d8dc)
            }))
    }
}

/// 按名称/大小/时间排序。
fn sort_rows(rows: &mut [LibRow], sort: SortBy) {
    match sort {
        SortBy::Name => rows.sort_by_key(|r| r.title.to_lowercase()),
        SortBy::Size => rows.sort_by(|a, b| b.size.cmp(&a.size)),
        SortBy::Time => rows.sort_by(|a, b| b.mtime.cmp(&a.mtime)),
    }
}

impl Focusable for EmuWindow {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for EmuWindow {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        window.focus(&self.focus_handle);
        let vp = window.viewport_size();

        let paused_badge = self
            .paused
            .then(|| {
                div()
                    .absolute()
                    .top_3()
                    .right_3()
                    .px_2()
                    .py_1()
                    .rounded(px(6.0))
                    .bg(gpui::rgba(0x000000b3))
                    .text_color(gpui::rgb(TEXT))
                    .text_size(px(12.0))
                    .child("已暂停 (Esc)")
                    .into_any_element()
            })
            .unwrap_or_else(|| div().into_any_element());

        let toast = self
            .badge_display
            .clone()
            .map(|text| {
                div()
                    .absolute()
                    .bottom_4()
                    .left_4()
                    .px_3()
                    .py_1_5()
                    .rounded(px(8.0))
                    .bg(gpui::rgba(0x000000d9))
                    .text_color(gpui::rgb(TEXT))
                    .text_size(px(12.0))
                    .child(text)
                    .into_any_element()
            })
            .unwrap_or_else(|| div().into_any_element());

        div()
            .track_focus(&self.focus_handle)
            .size_full()
            .flex()
            .flex_col()
            .relative()
            .bg(gpui::rgb(BG_MAIN))
            .text_color(gpui::rgb(TEXT))
            .on_key_down(cx.listener(Self::game_key_down))
            .on_key_up(cx.listener(Self::game_key_up))
            .on_drop::<ExternalPaths>(cx.listener(
                |this, paths: &ExternalPaths, _w, cx| {
                    this.import_paths(paths.paths().to_vec(), cx);
                },
            ))
            .on_action(cx.listener(Self::open_rom))
            .on_action(cx.listener(Self::toggle_pause))
            .on_action(cx.listener(Self::quit))
            .on_action(cx.listener(Self::save_slot))
            .on_action(cx.listener(Self::load_slot))
            .on_action(cx.listener(Self::slot_prev))
            .on_action(cx.listener(Self::slot_next))
            .on_action(cx.listener(Self::reset))
            .on_action(cx.listener(Self::toggle_fullscreen))
            // 顶部一体化工具栏
            .child(self.render_toolbar(cx))
            // 主体：左侧栏 + 右内容
            .child(
                div()
                    .flex_1()
                    .flex()
                    .overflow_hidden()
                    .child(self.render_sidebar(cx))
                    .child(
                        div()
                            .flex_1()
                            .relative()
                            .bg(gpui::rgb(BG_MAIN))
                            .child(self.render_main(vp, cx))
                            .child(paused_badge)
                            .child(toast)
                            .children((self.paused && self.has_rom && !self.settings_open)
                                .then(|| self.render_pause_menu(cx)))
                            .children(self.settings_open.then(|| self.render_settings(cx))),
                    ),
            )
            // 存档管理弹窗（按游戏独立）
            .children(self.save_dialog_open.then(|| self.render_save_dialog(cx)))
            // 滚动条拖动捕获层（全窗口，鼠标移出滚动条也能继续拖）
            .children(
                self.scroll_drag
                    .borrow()
                    .is_some()
                    .then(|| self.render_scroll_drag_layer(cx)),
            )
            // 右键菜单（窗口坐标，最后渲染保证在最上层）
            .children(
                self.context_menu
                    .as_ref()
                    .map(|m| self.render_context_menu(m, vp, cx)),
            )
    }
}

impl EmuWindow {
    /// 顶部工具栏：打开按钮 / 居中标题 / 高频操作图标。
    fn render_toolbar(&self, cx: &mut Context<Self>) -> AnyElement {
        let back_btn = self.image.is_some().then(|| {
            self.icon_btn("tb-back", "home", false)
                .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                    this.back_to_list(window, cx);
                }))
                .into_any_element()
        });

        div()
            .h(px(52.0))
            .flex()
            .items_center()
            .px_4()
            .gap_3()
            .bg(gpui::rgb(BG_TOOLBAR))
            .border_b_1()
            .border_color(gpui::rgb(DIVIDER))
            // 打开 ROM（主按钮）
            .child(
                div()
                    .id("tb-open")
                    .h(px(28.0))
                    .px_3()
                    .flex()
                    .items_center()
                    .gap_1_5()
                    .rounded(px(7.0))
                    .bg(gpui::rgb(ACCENT))
                    .text_color(gpui::rgb(TEXT))
                    .text_size(px(12.0))
                    .font_weight(FontWeight::MEDIUM)
                    .cursor_pointer()
                    .hover(|s| s.bg(gpui::rgb(0x1a8cff)))
                    .child(crate::icons::icon("folder-open", 14.0).text_color(gpui::rgb(TEXT)))
                    .child("打开 ROM")
                    .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                        this.open_rom(&OpenRom, window, cx);
                    })),
            )
            // 居中标题
            .child(
                div()
                    .flex_1()
                    .flex()
                    .justify_center()
                    .text_size(px(13.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(gpui::rgb(0xe5e7eb))
                    .child(self.window_title()),
            )
            // 右侧高频操作
            .child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .child(
                        self.icon_btn("tb-pause", if self.paused { "play" } else { "pause" }, self.paused)
                            .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                                this.toggle_pause(&TogglePause, window, cx);
                            })),
                    )
                    .child(
                        self.icon_btn("tb-saves", "save", self.save_dialog_open).on_click(
                            cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.save_dialog_open = !this.save_dialog_open;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        self.icon_btn("tb-reset", "reset", false)
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, _cx| {
                                let _ = this.worker.tx.send(EmuCommand::Reset);
                            })),
                    )
                    .child(
                        self.icon_btn("tb-search", "search", self.search_focus).on_click(
                            cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.search_focus = true;
                                cx.notify();
                            }),
                        ),
                    )
                    .child(
                        self.icon_btn("tb-full", "fullscreen", false).on_click(
                            cx.listener(|_this, _: &ClickEvent, window, _cx| {
                                window.toggle_fullscreen();
                            }),
                        ),
                    )
                    .child(
                        self.icon_btn("tb-settings", "settings", self.settings_open).on_click(
                            cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.capture = None;
                                this.settings_open = true;
                                cx.notify();
                            }),
                        ),
                    )
                    .children(back_btn),
            )
            .into_any_element()
    }

    /// 左侧分类侧栏：游戏库 / 游戏控制 / 存档管理 / 工具与设置。
    fn render_sidebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut navs: Vec<AnyElement> = Vec::new();
        for (nav, id) in [
            (Nav::All, "nav-all"),
            (Nav::Recent, "nav-recent"),
            (Nav::Favorites, "nav-favorites"),
            (Nav::Unknown, "nav-unknown"),
        ] {
            let active = self.nav == nav && self.image.is_none() && !self.settings_open;
            navs.push(
                self.side_row(id, nav.icon(), nav.title(), self.nav_count(nav).to_string(), active)
                    .on_click(cx.listener(move |this, _: &ClickEvent, window, cx| {
                        this.nav = nav;
                        this.settings_open = false;
                        this.search_focus = false;
                        if this.has_rom {
                            this.back_to_list(window, cx);
                        } else {
                            cx.notify();
                        }
                    }))
                    .into_any_element(),
            );
        }

        div()
            .w(px(SIDEBAR_W))
            .h_full()
            .flex()
            .flex_col()
            .bg(gpui::rgb(BG_SIDEBAR))
            .border_r_1()
            .border_color(gpui::rgb(DIVIDER))
            .py_2()
            .px_2()
            .child(
                div()
                    .id("side-scroll")
                    .flex_1()
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .child(self.side_group("游戏库"))
                    .children(navs)
                    .child(self.side_group("游戏控制"))
                    .child(
                        self.side_row(
                            "ctl-pause",
                            if self.paused { "play" } else { "pause" },
                            if self.paused { "继续" } else { "暂停" },
                            "Esc".into(),
                            self.paused && self.has_rom,
                        )
                        .on_click(cx.listener(|this, _: &ClickEvent, window, cx| {
                            this.toggle_pause(&TogglePause, window, cx);
                        })),
                    )
                    .child(
                        self.side_row("ctl-reset", "reset", "复位", "Ctrl+R".into(), false).on_click(
                            cx.listener(|this, _: &ClickEvent, _w, _cx| {
                                let _ = this.worker.tx.send(EmuCommand::Reset);
                            }),
                        ),
                    )
                    .child(
                        self.side_row(
                            "ctl-ff",
                            "forward",
                            "快进",
                            if self.fast_forward { "开".into() } else { "Tab".into() },
                            self.fast_forward,
                        )
                        .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                            this.fast_forward = !this.fast_forward;
                            let _ = this.worker.tx.send(EmuCommand::FastForward(this.fast_forward));
                            cx.notify();
                        })),
                    )
                    .child(self.side_group("工具与设置"))
                    .child(
                        self.side_row(
                            "tool-fit",
                            "monitor",
                            "画面缩放",
                            self.config.fit.label().into(),
                            false,
                        )
                        .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                            this.cycle_fit(true, cx);
                        })),
                    )
                    .child(
                        self.side_row("tool-settings", "settings", "偏好设置", String::new(), self.settings_open)
                            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                this.capture = None;
                                this.settings_open = true;
                                cx.notify();
                            })),
                    ),
            )
            .child(
                div()
                    .px_2()
                    .pt_2()
                    .text_size(px(11.0))
                    .text_color(gpui::rgb(0x6b7280))
                    .child("rsnes · NES 模拟器"),
            )
            .into_any_element()
    }

    /// 主内容区：游戏画面 / 游戏库。
    fn render_main(&self, vp: Size<gpui::Pixels>, cx: &mut Context<Self>) -> AnyElement {
        if self.image.is_some() {
            return self.render_game(vp);
        }
        self.render_library(vp, cx)
    }

    /// 游戏画面（按缩放模式）。
    fn render_game(&self, vp: Size<gpui::Pixels>) -> AnyElement {
        let Some(ri) = self.image.clone() else {
            return div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(gpui::rgb(TEXT_SECONDARY))
                .child("加载中…")
                .into_any_element();
        };
        let base = img(ImageSource::Render(ri)).id("game");
        let sized = match self.config.fit {
            FitMode::Contain => base.size_full().object_fit(ObjectFit::Contain),
            FitMode::Fill => base.size_full().object_fit(ObjectFit::Fill),
            FitMode::Integer => {
                let scale = ((vp.width.to_f64() / 256.0).min(vp.height.to_f64() / 240.0))
                    .floor()
                    .max(1.0) as f32;
                base.w(px(256.0 * scale)).h(px(240.0 * scale))
            }
        };
        div()
            .size_full()
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui::black())
            .child(sized)
            .into_any_element()
    }

    /// 游戏库：顶部操作栏（搜索/视图/排序）+ 列表或网格。
    fn render_library(&self, vp: Size<gpui::Pixels>, cx: &mut Context<Self>) -> AnyElement {
        let rows = self.library_rows();
        let count = rows.len();

        // 顶部操作栏
        let search_box = div()
            .id("search")
            .h(px(28.0))
            .w(px(240.0))
            .flex()
            .items_center()
            .gap_2()
            .px_2()
            .rounded(px(7.0))
            .bg(gpui::rgb(0x262626))
            .when(self.search_focus, |s| s.border_1().border_color(gpui::rgb(ACCENT)))
            .cursor_text()
            .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                this.search_focus = true;
                cx.notify();
            }))
            .child(crate::icons::icon("search", 13.0).text_color(gpui::rgb(TEXT_SECONDARY)))
            .child(
                div()
                    .flex_1()
                    .text_size(px(12.0))
                    .text_ellipsis()
                    .text_color(if self.search.is_empty() {
                        gpui::rgb(0x6b7280)
                    } else {
                        gpui::rgb(TEXT)
                    })
                    .child(if self.search.is_empty() {
                        "搜索游戏".to_string()
                    } else {
                        format!("{}{}", self.search, if self.search_focus { "|" } else { "" })
                    }),
            );

        let seg = |id: &'static str, name: &'static str, label: &'static str, active: bool| -> Stateful<gpui::Div> {
            div()
                .id(id)
                .h(px(24.0))
                .px_2()
                .flex()
                .items_center()
                .gap_1()
                .rounded(px(5.0))
                .text_size(px(11.0))
                .cursor_pointer()
                .when(active, |s| s.bg(gpui::rgb(0x3a3a3a)))
                .when(!active, |s| s.hover(|s| s.bg(gpui::rgb(HOVER))))
                .child(crate::icons::icon(name, 12.0).text_color(if active {
                    gpui::rgb(TEXT)
                } else {
                    gpui::rgb(TEXT_SECONDARY)
                }))
                .child(
                    div()
                        .text_color(if active {
                            gpui::rgb(TEXT)
                        } else {
                            gpui::rgb(TEXT_SECONDARY)
                        })
                        .child(label),
                )
        };

        let header = div()
            .h(px(52.0))
            .flex()
            .items_center()
            .px_4()
            .gap_3()
            .child(search_box)
            .child(
                div()
                    .flex_1()
                    .text_size(px(11.0))
                    .text_color(gpui::rgb(0x6b7280))
                    .child(format!("{count} 个游戏")),
            )
            // 排序
            .child(
                div()
                    .id("sort")
                    .h(px(24.0))
                    .px_2()
                    .flex()
                    .items_center()
                    .gap_1()
                    .rounded(px(5.0))
                    .text_size(px(11.0))
                    .text_color(gpui::rgb(TEXT_SECONDARY))
                    .cursor_pointer()
                    .hover(|s| s.bg(gpui::rgb(HOVER)))
                    .child(format!("排序：{}", self.sort.label()))
                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                        this.sort = this.sort.next();
                        cx.notify();
                    })),
            )
            // 视图切换
            .child(
                div()
                    .flex()
                    .gap_1()
                    .child(seg("vm-list", "list", "列表", self.view_mode == ViewMode::List).on_click(
                        cx.listener(|this, _: &ClickEvent, _w, cx| {
                            this.view_mode = ViewMode::List;
                            cx.notify();
                        }),
                    ))
                    .child(seg("vm-grid", "grid", "网格", self.view_mode == ViewMode::Grid).on_click(
                        cx.listener(|this, _: &ClickEvent, _w, cx| {
                            this.view_mode = ViewMode::Grid;
                            cx.notify();
                        }),
                    )),
            );

        let body = if rows.is_empty() {
            self.render_empty()
        } else {
            match self.view_mode {
                ViewMode::List => self.render_list(rows, cx),
                ViewMode::Grid => self.render_grid(rows, vp, cx),
            }
        };

        div()
            .size_full()
            .flex()
            .flex_col()
            .child(header)
            .child(div().flex_1().overflow_hidden().child(body))
            .into_any_element()
    }

    fn render_empty(&self) -> AnyElement {
        let (title, hint) = if self.nav == Nav::Unknown {
            ("没有未识别的 ROM".to_string(), "所有游戏文件都已成功解析 iNES 头部".to_string())
        } else if !self.search.trim().is_empty() {
            ("没有匹配结果".to_string(), "试试换个关键字，或按 Esc 清空搜索".to_string())
        } else {
            (
                "游戏库为空".to_string(),
                format!("把 .nes / .fds 文件拖进窗口，或放到工作目录的 {ROM_DIR}/ 下"),
            )
        };
        div()
            .size_full()
            .flex()
            .flex_col()
            .items_center()
            .justify_center()
            .gap_2()
            .child(
                div()
                    .text_size(px(15.0))
                    .font_weight(FontWeight::MEDIUM)
                    .text_color(gpui::rgb(0xd6d8dc))
                    .child(title),
            )
            .child(
                div()
                    .text_size(px(12.0))
                    .text_color(gpui::rgb(TEXT_SECONDARY))
                    .child(hint),
            )
            .into_any_element()
    }

    /// 列表视图（虚拟滚动，行高 48）。
    fn render_list(&self, rows: Vec<LibRow>, cx: &mut Context<Self>) -> AnyElement {
        let weak = cx.entity().downgrade();
        let deco_weak = weak.clone();
        let cur = self.cur_rom.clone();
        let count = rows.len();
        div()
            .size_full()
            .flex()
            .flex_col()
            .pl_4()
            .pt_1()
            .child(
                gpui::uniform_list("lib-list", count, move |range, _w, _cx| {
                    range
                        .filter_map(|i| rows.get(i))
                        .map(|row| {
                            let is_cur = cur.as_ref() == Some(&row.path);
                            list_row(row.clone(), is_cur, weak.clone())
                        })
                        .collect::<Vec<_>>()
                })
                .track_scroll(self.list_scroll.clone())
                .with_decoration(ScrollbarDecoration::new(
                    self.list_scroll.clone(),
                    self.scroll_drag.clone(),
                    deco_weak,
                ))
                .h_full(),
            )
            .into_any_element()
    }

    /// 网格视图（虚拟滚动，每行 N 张卡片）。
    fn render_grid(&self, rows: Vec<LibRow>, vp: Size<gpui::Pixels>, cx: &mut Context<Self>) -> AnyElement {
        const GAP: f32 = 12.0;
        let content_w = (vp.width.to_f64() as f32 - SIDEBAR_W - 32.0).max(240.0);
        let cols = (((content_w + GAP) / 148.0).floor() as usize).clamp(2, 8);
        let card_w = ((content_w - GAP * (cols - 1) as f32) / cols as f32).max(96.0);
        let weak = cx.entity().downgrade();
        let deco_weak = weak.clone();
        let cur = self.cur_rom.clone();
        let count = rows.len();
        let row_count = count.div_ceil(cols);

        div()
            .size_full()
            .pl_4()
            .pt_1()
            .child(
                gpui::uniform_list("lib-grid", row_count, move |range, _w, _cx| {
                    range
                        .filter_map(|r| {
                            let start = r * cols;
                            if start >= count {
                                return None;
                            }
                            let end = (start + cols).min(count);
                            let mut cards: Vec<AnyElement> = Vec::new();
                            for row in &rows[start..end] {
                                let is_cur = cur.as_ref() == Some(&row.path);
                                cards.push(grid_card(row.clone(), is_cur, card_w, weak.clone()));
                            }
                            // 补齐空位，保持每行等高
                            for _ in end - start..cols {
                                cards.push(div().w(px(card_w)).into_any_element());
                            }
                            Some(
                                div()
                                    .w_full()
                                    .h(px(CARD_H))
                                    .flex()
                                    .gap(px(GAP))
                                    .py(px(4.0))
                                    .children(cards)
                                    .into_any_element(),
                            )
                        })
                        .collect::<Vec<_>>()
                })
                .track_scroll(self.grid_scroll.clone())
                .with_decoration(ScrollbarDecoration::new(
                    self.grid_scroll.clone(),
                    self.scroll_drag.clone(),
                    deco_weak,
                ))
                .h_full(),
            )
            .into_any_element()
    }

    /// 滚动条拖动期间的透明捕获层：全窗口接收鼠标移动/抬起，
    /// 避免指针离开滚动条 14px 命中区后拖动中断。
    fn render_scroll_drag_layer(&self, cx: &mut Context<Self>) -> AnyElement {
        div()
            .id("scroll-drag-layer")
            .absolute()
            .inset_0()
            .on_mouse_move(cx.listener(|this, e: &gpui::MouseMoveEvent, w, _cx| {
                let (target, handle) = {
                    let guard = this.scroll_drag.borrow();
                    let Some(d) = guard.as_ref() else { return };
                    let dy = e.position.y.to_f64() as f32 - d.start_y;
                    let t = (d.start_offset + dy / d.travel * d.max_scroll)
                        .clamp(0.0, d.max_scroll);
                    (t, d.handle.clone())
                };
                handle
                    .0
                    .borrow()
                    .base_handle
                    .set_offset(point(px(0.0), px(-target)));
                w.refresh();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _: &gpui::MouseUpEvent, _w, cx| {
                    *this.scroll_drag.borrow_mut() = None;
                    cx.notify();
                }),
            )
            // 兜底：若在窗口外松开导致错过 mouse_up，下一次按下即结束拖动
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, _: &gpui::MouseDownEvent, _w, cx| {
                    *this.scroll_drag.borrow_mut() = None;
                    cx.notify();
                }),
            )
            .into_any_element()
    }

    /// 暂停菜单浮层（Esc）：继续 / 复位 / 存读档 / 设置 / 返回列表。
    fn render_pause_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        let item = |id: &'static str, label: &str, hotkey: &'static str| {
            div()
                .id(id)
                .h(px(34.0))
                .flex()
                .items_center()
                .justify_between()
                .px_3()
                .rounded(px(7.0))
                .hover(|s| s.bg(gpui::rgb(HOVER)))
                .cursor_pointer()
                .text_size(px(13.0))
                .child(label.to_string())
                .child(
                    div()
                        .text_color(gpui::rgb(TEXT_SECONDARY))
                        .text_size(px(11.0))
                        .child(hotkey),
                )
        };
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui::rgba(0x000000b3))
            .child(
                div()
                    .w(px(260.0))
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_3()
                    .rounded(px(12.0))
                    .bg(gpui::rgb(0x232323))
                    .shadow_lg()
                    .child(
                        div()
                            .px_1()
                            .pb_2()
                            .text_size(px(14.0))
                            .font_weight(FontWeight::SEMIBOLD)
                            .child("已暂停"),
                    )
                    .child(item("pm-resume", "继续", "Esc").on_click(cx.listener(
                        |this, _: &ClickEvent, window, cx| {
                            this.toggle_pause(&TogglePause, window, cx);
                        },
                    )))
                    .child(item("pm-reset", "复位", "Ctrl+R").on_click(cx.listener(
                        |this, _: &ClickEvent, _w, _cx| {
                            let _ = this.worker.tx.send(EmuCommand::Reset);
                        },
                    )))
                    .child(item("pm-saves", "存档管理", "").on_click(cx.listener(
                        |this, _: &ClickEvent, _w, cx| {
                            this.save_dialog_open = true;
                            cx.notify();
                        },
                    )))
                    .child(item("pm-settings", "设置", "").on_click(cx.listener(
                        |this, _: &ClickEvent, _w, cx| {
                            this.capture = None;
                            this.settings_open = true;
                            cx.notify();
                        },
                    )))
                    .child(item("pm-back", "返回游戏库", "").on_click(cx.listener(
                        |this, _: &ClickEvent, window, cx| {
                            this.back_to_list(window, cx);
                        },
                    ))),
            )
            .into_any_element()
    }

    /// 游戏条目右键菜单：开始游戏 / 收藏 / 显示位置 / 复制路径 / 重新识别。
    fn render_context_menu(
        &self,
        m: &ContextMenuState,
        vp: Size<gpui::Pixels>,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let w = 196.0f32;
        let h = 224.0f32;
        let max_x = (vp.width.to_f64() as f32 - w - 8.0).max(8.0);
        let max_y = (vp.height.to_f64() as f32 - h - 8.0).max(8.0);
        let x = (m.pos.x.to_f64() as f32).min(max_x).max(8.0);
        let y = (m.pos.y.to_f64() as f32).min(max_y).max(8.0);

        let item = |id: &'static str, label: String, danger: bool| -> Stateful<gpui::Div> {
            div()
                .id(id)
                .h(px(30.0))
                .flex()
                .items_center()
                .px_3()
                .rounded(px(5.0))
                .text_size(px(12.0))
                .cursor_pointer()
                .when(danger, |s| s.text_color(gpui::rgb(0xff7b72)))
                .when(!danger, |s| s.text_color(gpui::rgb(0xe5e7eb)))
                .hover(|s| s.bg(gpui::rgb(0x3a3a3a)))
                .child(label)
        };

        let path = m.path.clone();
        let fav_label = if m.favorite { "从收藏移除" } else { "添加到收藏" };

        // 全屏透明层：点击菜单外区域关闭（菜单内点击交给菜单项自己处理，
        // 避免按下即关闭导致菜单项收不到 click）。
        let hit_w = w;
        let hit_h = 260.0f32;
        div()
            .id("ctx-backdrop")
            .absolute()
            .inset_0()
            .on_mouse_down(MouseButton::Left, cx.listener(move |this, e: &gpui::MouseDownEvent, _w, cx| {
                let mx = e.position.x.to_f64() as f32;
                let my = e.position.y.to_f64() as f32;
                let inside = mx >= x && mx <= x + hit_w && my >= y && my <= y + hit_h;
                if !inside {
                    this.context_menu = None;
                    cx.notify();
                }
            }))
            .on_mouse_down(MouseButton::Right, cx.listener(move |this, e: &gpui::MouseDownEvent, _w, cx| {
                let mx = e.position.x.to_f64() as f32;
                let my = e.position.y.to_f64() as f32;
                let inside = mx >= x && mx <= x + hit_w && my >= y && my <= y + hit_h;
                if !inside {
                    this.context_menu = None;
                    cx.notify();
                }
            }))
            .child(
                div()
                    .id("ctx-menu")
                    .absolute()
                    .left(px(x))
                    .top(px(y))
                    .w(px(w))
                    .flex()
                    .flex_col()
                    .gap_0p5()
                    .p_1()
                    .rounded(px(8.0))
                    .bg(gpui::rgb(0x2a2a2a))
                    .shadow_lg()
                    // 标题
                    .child(
                        div()
                            .px_3()
                            .py_1()
                            .text_size(px(11.0))
                            .text_color(gpui::rgb(TEXT_SECONDARY))
                            .text_ellipsis()
                            .child(m.title.clone()),
                    )
                    .child(div().h(px(1.0)).mx_2().bg(gpui::rgb(DIVIDER)))
                    .child(
                        item("ctx-play", "开始游戏".into(), false).on_click({
                            let path = path.clone();
                            cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                this.context_menu = None;
                                this.load_rom_path(path.clone(), cx);
                            })
                        }),
                    )
                    .child(
                        item("ctx-fav", fav_label.into(), false).on_click({
                            let path = path.clone();
                            cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                this.toggle_favorite(Path::new(&path), cx);
                                this.context_menu = None;
                                cx.notify();
                            })
                        }),
                    )
                    .child(
                        item("ctx-reveal", "在文件管理器中显示".into(), false).on_click({
                            let path = path.clone();
                            cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                reveal_in_file_manager(&path);
                                this.context_menu = None;
                                cx.notify();
                            })
                        }),
                    )
                    .child(
                        item("ctx-copy", "复制文件路径".into(), false).on_click({
                            let path = path.clone();
                            cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                cx.write_to_clipboard(ClipboardItem::new_string(
                                    path.display().to_string(),
                                ));
                                this.context_menu = None;
                                this.set_toast("已复制路径");
                                cx.notify();
                            })
                        }),
                    )
                    .child(div().h(px(1.0)).mx_2().bg(gpui::rgb(DIVIDER)))
                    .child(
                        item("ctx-rescan", "重新识别".into(), false).on_click(cx.listener(
                            |this, _: &ClickEvent, _w, cx| {
                                this.rom_list = rom_browser::scan_rom_dir(Path::new(ROM_DIR))
                                    .unwrap_or_default();
                                this.context_menu = None;
                                this.set_toast("已重新扫描 rom/");
                                cx.notify();
                            },
                        )),
                    )
                    .child(
                        item("ctx-remove", "从库中移除（删除文件）".into(), true).on_click({
                            let path = path.clone();
                            cx.listener(move |this, _: &ClickEvent, _w, cx| {
                                if std::fs::remove_file(&path).is_ok() {
                                    this.rom_list =
                                        rom_browser::scan_rom_dir(Path::new(ROM_DIR))
                                            .unwrap_or_default();
                                    this.recent = rom_browser::load_recent();
                                    this.set_toast("已删除文件");
                                } else {
                                    this.set_toast("删除失败（文件可能被占用）");
                                }
                                this.context_menu = None;
                                cx.notify();
                            })
                        }),
                    ),
            )
            .into_any_element()
    }

    /// 存档管理弹窗：仅针对当前游戏（`<rom>.stateN`），10 个槽位独立存/读/删。
    fn render_save_dialog(&self, cx: &mut Context<Self>) -> AnyElement {
        let game = self
            .cur_rom
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|n| rom_browser::display_name(&n.to_string_lossy()))
            .unwrap_or_else(|| "未加载游戏".to_string());
        let has_game = self.cur_rom.is_some();

        let small_btn = |id: String, label: &'static str, enabled: bool| -> Stateful<gpui::Div> {
            div()
                .id(gpui::SharedString::from(id))
                .h(px(24.0))
                .px_2()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .text_size(px(11.0))
                .cursor_pointer()
                .when(enabled, |s| {
                    s.bg(gpui::rgb(HOVER))
                        .text_color(gpui::rgb(0xe5e7eb))
                        .hover(|s| s.bg(gpui::rgb(0x3a3a3a)))
                })
                .when(!enabled, |s| s.bg(gpui::rgb(0x242424)).text_color(gpui::rgb(0x4b4f56)))
                .child(label)
        };

        let mut rows: Vec<AnyElement> = Vec::new();
        for n in 1..=SLOT_COUNT {
            let meta = self.state_meta(n);
            let exists = meta.is_some();
            let meta_text = match &meta {
                Some((len, age)) => format!("{age} · {:.1} KB", *len as f64 / 1024.0),
                None => "空槽位".into(),
            };
            let is_cur = self.slot == n;

            let save_btn = small_btn(format!("sd-save-{n}"), "存档", has_game);
            let save_btn = if has_game {
                save_btn.on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                    this.slot = n;
                    let _ = this.worker.tx.send(EmuCommand::SaveState { slot: n });
                    cx.notify();
                }))
            } else {
                save_btn
            };
            let load_btn = small_btn(format!("sd-load-{n}"), "读取", has_game && exists);
            let load_btn = if has_game && exists {
                load_btn.on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                    this.slot = n;
                    let _ = this.worker.tx.send(EmuCommand::LoadState { slot: n });
                    cx.notify();
                }))
            } else {
                load_btn
            };
            let del_btn = small_btn(format!("sd-del-{n}"), "删除", exists);
            let del_btn = if exists {
                del_btn.on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                    if let Some(p) = this.state_path(n) {
                        if std::fs::remove_file(&p).is_ok() {
                            this.set_toast(format!("已删除槽 {n}"));
                        } else {
                            this.set_toast("删除失败（文件可能被占用）");
                        }
                    }
                    cx.notify();
                }))
            } else {
                del_btn
            };

            rows.push(
                div()
                    .id(gpui::SharedString::from(format!("sd-row-{n}")))
                    .h(px(52.0))
                    .flex()
                    .items_center()
                    .gap_3()
                    .px_3()
                    .rounded(px(8.0))
                    .bg(gpui::rgb(0x1e1e1e))
                    .when(is_cur, |s| s.bg(gpui::rgb(0x24272b)))
                    .hover(|s| s.bg(gpui::rgb(0x262626)))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                        this.slot = n;
                        this.show_slot_badge();
                        cx.notify();
                    }))
                    .child(crate::icons::icon(
                        if exists { "circle-filled" } else { "circle-outline" },
                        13.0,
                    )
                    .text_color(if exists {
                        gpui::rgb(ACCENT)
                    } else {
                        gpui::rgb(0x4b4f56)
                    }))
                    .child(
                        div()
                            .flex_1()
                            .flex()
                            .flex_col()
                            .gap_0p5()
                            .child(
                                div()
                                    .text_size(px(13.0))
                                    .font_weight(FontWeight::MEDIUM)
                                    .child(format!("槽 {n}{}", if is_cur { "（当前）" } else { "" })),
                            )
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(gpui::rgb(TEXT_SECONDARY))
                                    .child(meta_text),
                            ),
                    )
                    .child(save_btn)
                    .child(load_btn)
                    .child(del_btn)
                    .into_any_element(),
            );
        }

        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui::rgba(0x000000cc))
            .child(
                div()
                    .id("save-dialog")
                    .w(px(560.0))
                    .max_h(px(600.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_4()
                    .rounded(px(12.0))
                    .bg(gpui::rgb(0x232323))
                    .shadow_lg()
                    // 标题
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .pb_1()
                            .child(
                                div()
                                    .flex()
                                    .flex_col()
                                    .gap_0p5()
                                    .child(
                                        div()
                                            .text_size(px(15.0))
                                            .font_weight(FontWeight::SEMIBOLD)
                                            .child("存档"),
                                    )
                                    .child(
                                        div()
                                            .text_size(px(11.0))
                                            .text_color(gpui::rgb(TEXT_SECONDARY))
                                            .child(game),
                                    ),
                            )
                            .child(
                                div()
                                    .id("sd-close")
                                    .h(px(24.0))
                                    .px_3()
                                    .flex()
                                    .items_center()
                                    .justify_center()
                                    .rounded(px(5.0))
                                    .bg(gpui::rgb(HOVER))
                                    .hover(|s| s.bg(gpui::rgb(0x3a3a3a)))
                                    .cursor_pointer()
                                    .text_size(px(12.0))
                                    .child("关闭 (Esc)")
                                    .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                        this.save_dialog_open = false;
                                        cx.notify();
                                    })),
                            ),
                    )
                    .children(rows)
                    .child(
                        div()
                            .pt_1()
                            .text_size(px(11.0))
                            .text_color(gpui::rgb(0x6b7280))
                            .child("存档按游戏独立保存于 ROM 同目录（.state1–.state10）"),
                    ),
            )
            .into_any_element()
    }

    /// 调整音量（±delta）并下发 worker + 写盘。
    fn adjust_volume(&mut self, delta: f32, cx: &mut Context<Self>) {
        self.config.volume = (self.config.volume + delta).clamp(0.0, 1.0);
        let _ = self.worker.tx.send(EmuCommand::SetVolume(self.config.volume));
        config::save(&self.config);
        cx.notify();
    }

    /// 循环切换缩放模式。
    fn cycle_fit(&mut self, forward: bool, cx: &mut Context<Self>) {
        const MODES: [FitMode; 3] = [FitMode::Contain, FitMode::Fill, FitMode::Integer];
        let idx = MODES.iter().position(|m| *m == self.config.fit).unwrap_or(0);
        let next = if forward { (idx + 1) % 3 } else { (idx + 2) % 3 };
        self.config.fit = MODES[next];
        config::save(&self.config);
        cx.notify();
    }

    /// 设置浮层：音量 / 画面缩放 / P1·P2 按键映射。
    fn render_settings(&self, cx: &mut Context<Self>) -> AnyElement {
        let step_btn = |id: &'static str, name: &'static str| -> Stateful<gpui::Div> {
            div()
                .id(id)
                .min_w(px(26.0))
                .h(px(24.0))
                .px_2()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .bg(gpui::rgb(HOVER))
                .hover(|s| s.bg(gpui::rgb(0x343434)))
                .cursor_pointer()
                .child(crate::icons::icon(name, 13.0).text_color(gpui::rgb(0xd6d8dc)))
        };
        let text_btn = |id: &'static str, label: &'static str| -> Stateful<gpui::Div> {
            div()
                .id(id)
                .h(px(24.0))
                .px_3()
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .bg(gpui::rgb(HOVER))
                .hover(|s| s.bg(gpui::rgb(0x343434)))
                .cursor_pointer()
                .text_size(px(12.0))
                .child(label)
        };
        let setting_row = |label: &'static str,
                           control: AnyElement,
                           key: &'static str|
         -> Stateful<gpui::Div> {
            div()
                .id(key)
                .h(px(44.0))
                .flex()
                .items_center()
                .justify_between()
                .px_3()
                .rounded(px(8.0))
                .bg(gpui::rgb(0x1e1e1e))
                .child(
                    div()
                        .text_size(px(13.0))
                        .font_weight(FontWeight::MEDIUM)
                        .child(label),
                )
                .child(control)
        };
        let player_tab = |id: &'static str, label: &'static str, active: bool| -> Stateful<gpui::Div> {
            div()
                .id(id)
                .h(px(24.0))
                .px_3()
                .flex()
                .items_center()
                .rounded(px(5.0))
                .text_size(px(12.0))
                .cursor_pointer()
                .when(active, |s| s.bg(gpui::rgb(ACCENT)).text_color(gpui::rgb(TEXT)))
                .when(!active, |s| {
                    s.bg(gpui::rgb(HOVER))
                        .text_color(gpui::rgb(TEXT_SECONDARY))
                        .hover(|s| s.bg(gpui::rgb(0x343434)))
                })
                .child(label)
        };

        let vol_pct = format!("{}%", (self.config.volume * 100.0).round() as i64);
        let volume_control = div()
            .flex()
            .items_center()
            .gap_2()
            .child(step_btn("vol-dec", "minus").on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                this.adjust_volume(-0.05, cx);
            })))
            .child(
                div()
                    .min_w(px(44.0))
                    .text_center()
                    .text_size(px(12.0))
                    .text_color(gpui::rgb(TEXT_SECONDARY))
                    .child(vol_pct),
            )
            .child(step_btn("vol-inc", "plus").on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                this.adjust_volume(0.05, cx);
            })))
            .into_any_element();

        let fit_control = div()
            .flex()
            .items_center()
            .gap_2()
            .child(step_btn("fit-dec", "chevron-left").on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                this.cycle_fit(false, cx);
            })))
            .child(
                div()
                    .min_w(px(84.0))
                    .text_center()
                    .text_size(px(12.0))
                    .text_color(gpui::rgb(TEXT_SECONDARY))
                    .child(self.config.fit.label()),
            )
            .child(step_btn("fit-inc", "chevron-right").on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                this.cycle_fit(true, cx);
            })))
            .into_any_element();

        let mut key_rows: Vec<AnyElement> = Vec::new();
        for b in config::all_buttons() {
            let capturing = self.capture == Some((self.settings_player, b));
            let key_text = if capturing {
                "按任意键…".to_string()
            } else {
                config::player_keys(&self.config, self.settings_player).get(b).to_string()
            };
            let row_key = format!("key-{}", config::button_label(b));
            key_rows.push(
                div()
                    .id(gpui::SharedString::from(row_key))
                    .h(px(36.0))
                    .flex()
                    .items_center()
                    .justify_between()
                    .px_3()
                    .rounded(px(7.0))
                    .hover(|s| s.bg(gpui::rgb(HOVER)))
                    .cursor_pointer()
                    .on_click(cx.listener(move |this, _: &ClickEvent, _w, cx| {
                        this.capture = Some((this.settings_player, b));
                        cx.notify();
                    }))
                    .child(
                        div()
                            .text_size(px(13.0))
                            .child(config::button_label(b).to_string()),
                    )
                    .child(
                        div()
                            .min_w(px(64.0))
                            .h(px(22.0))
                            .px_2()
                            .flex()
                            .items_center()
                            .justify_center()
                            .rounded(px(5.0))
                            .bg(gpui::rgb(0x2a2a2a))
                            .text_size(px(11.0))
                            .text_color(if capturing {
                                gpui::rgb(ACCENT)
                            } else {
                                gpui::rgb(TEXT_SECONDARY)
                            })
                            .child(key_text),
                    )
                    .into_any_element(),
            );
        }

        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(gpui::rgba(0x000000cc))
            .child(
                div()
                    .id("settings-scroll")
                    .w(px(460.0))
                    .max_h(px(560.0))
                    .overflow_y_scroll()
                    .flex()
                    .flex_col()
                    .gap_1()
                    .p_4()
                    .rounded(px(12.0))
                    .bg(gpui::rgb(0x232323))
                    .shadow_lg()
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .pb_2()
                            .child(
                                div()
                                    .text_size(px(15.0))
                                    .font_weight(FontWeight::SEMIBOLD)
                                    .child("设置"),
                            )
                            .child(text_btn("set-close", "关闭 (Esc)").on_click(cx.listener(
                                |this, _: &ClickEvent, _w, cx| {
                                    this.settings_open = false;
                                    this.capture = None;
                                    cx.notify();
                                },
                            ))),
                    )
                    .child(setting_row("音量", volume_control, "set-volume"))
                    .child(setting_row("画面缩放", fit_control, "set-fit"))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px_1()
                            .pt_3()
                            .pb_1()
                            .child(
                                div()
                                    .text_size(px(11.0))
                                    .text_color(gpui::rgb(TEXT_SECONDARY))
                                    .child("按键映射（点击后按任意键）"),
                            )
                            .child(
                                div()
                                    .flex()
                                    .gap_1()
                                    .child(player_tab("tab-p1", "P1", self.settings_player == 0)
                                        .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                            this.settings_player = 0;
                                            this.capture = None;
                                            cx.notify();
                                        })))
                                    .child(player_tab("tab-p2", "P2", self.settings_player == 1)
                                        .on_click(cx.listener(|this, _: &ClickEvent, _w, cx| {
                                            this.settings_player = 1;
                                            this.capture = None;
                                            cx.notify();
                                        }))),
                            ),
                    )
                    .child(
                        div()
                            .px_1()
                            .pb_1()
                            .text_size(px(11.0))
                            .text_color(gpui::rgb(0x6b7280))
                            .child(match self.settings_player {
                                0 => "P1 默认：Z / X 动作，方向键移动，Enter 开始，Shift 选择",
                                _ => "P2 默认：N / M 动作，I J K L 移动，O 开始，P 选择",
                            }),
                    )
                    .children(key_rows),
            )
            .into_any_element()
    }
}

/// 是否为可识别的 ROM 文件（.nes/.fds）。
fn is_rom_file(p: &Path) -> bool {
    p.extension()
        .map(|e| {
            let e = e.to_string_lossy().to_lowercase();
            e == "nes" || e == "fds"
        })
        .unwrap_or(false)
}

/// 递归收集目录下的 ROM（层级上限防误拖系统目录）。
fn collect_roms(root: &Path, out: &mut Vec<PathBuf>) {
    let mut stack = vec![root.to_path_buf()];
    let mut visited = 0usize;
    while let Some(dir) = stack.pop() {
        visited += 1;
        if visited > 512 {
            break;
        }
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for entry in rd.flatten() {
            let p = entry.path();
            if p.is_dir() {
                stack.push(p);
            } else if is_rom_file(&p) {
                out.push(p);
            }
        }
    }
}

/// 在系统文件管理器中定位文件。
fn reveal_in_file_manager(path: &Path) {
    #[cfg(target_os = "windows")]
    {
        let _ = std::process::Command::new("explorer")
            .arg(format!("/select,{}", path.display()))
            .spawn();
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg("-R").arg(path).spawn();
    }
    #[cfg(all(unix, not(target_os = "macos")))]
    {
        let dir = path.parent().unwrap_or(path);
        let _ = std::process::Command::new("xdg-open").arg(dir).spawn();
    }
}

/// 列表/网格的竖向滚动条（`uniform_list` 装饰元素，随列表重绘自动重算位置）。
#[derive(Clone)]
struct ScrollbarDecoration {
    handle: UniformListScrollHandle,
    drag: Rc<RefCell<Option<ScrollDragState>>>,
    weak: gpui::WeakEntity<EmuWindow>,
}

impl ScrollbarDecoration {
    fn new(
        handle: UniformListScrollHandle,
        drag: Rc<RefCell<Option<ScrollDragState>>>,
        weak: gpui::WeakEntity<EmuWindow>,
    ) -> Self {
        Self { handle, drag, weak }
    }
}

impl UniformListDecoration for ScrollbarDecoration {
    fn compute(
        &self,
        _visible: Range<usize>,
        bounds: Bounds<gpui::Pixels>,
        scroll_offset: Point<gpui::Pixels>,
        item_height: gpui::Pixels,
        item_count: usize,
        _window: &mut Window,
        _cx: &mut App,
    ) -> AnyElement {
        let view_h = bounds.size.height.to_f64() as f32;
        let content_h = item_height.to_f64() as f32 * item_count as f32;
        let max_scroll = (content_h - view_h).max(0.0);
        if item_count == 0 || view_h <= 1.0 || max_scroll <= 1.0 {
            return div().into_any_element();
        }

        // 注意：本版本 gpui 传给装饰层的 bounds 已叠加滚动偏移（scroll_offset），
        // 所以这里要反向补偿，让滚动条固定在视口上而不是跟着内容走。
        let scroll_y = scroll_offset.y.to_f64() as f32;
        let origin_y = bounds.origin.y.to_f64() as f32 - scroll_y;
        // macOS 悬浮滚动条：细长圆角滑块、半透明、贴右边缘，两侧留安全边距。
        let pad = 3.0f32;
        let track_h = (view_h - pad * 2.0).max(1.0);
        let ratio = view_h / content_h;
        let thumb_h = (track_h * ratio).clamp(24.0, track_h);
        let travel = (track_h - thumb_h).max(1.0);
        // div 滚动偏移向下为负值。
        let offset = (-scroll_y).clamp(0.0, max_scroll);
        let thumb_top = travel * (offset / max_scroll);
        let dragging = self.drag.borrow().is_some();
        // 装饰元素原点 = 内容坐标，向上提回视口顶部。
        let track_top = -scroll_y + pad;

        let down_handle = self.handle.clone();
        let down_drag = self.drag.clone();
        let down_weak = self.weak.clone();

        div()
            .size_full()
            .relative()
            .child(
                div()
                    .id("scrollbar-track")
                    .absolute()
                    .top(px(track_top))
                    .right(px(0.0))
                    .w(px(14.0))
                    .h(px(track_h))
                    // 按下：跳转到该位置并进入拖动（拖动由视图层全窗口捕获层接管）
                    .on_mouse_down(MouseButton::Left, move |e, w, cx| {
                        let rel = e.position.y.to_f64() as f32 - origin_y;
                        let target =
                            ((rel - thumb_h * 0.5) / travel * max_scroll).clamp(0.0, max_scroll);
                        down_handle
                            .0
                            .borrow()
                            .base_handle
                            .set_offset(point(px(0.0), px(-target)));
                        *down_drag.borrow_mut() = Some(ScrollDragState {
                            start_y: e.position.y.to_f64() as f32,
                            start_offset: target,
                            max_scroll,
                            travel,
                            handle: down_handle.clone(),
                        });
                        let _ = down_weak.update(cx, |_this, cx| cx.notify());
                        w.refresh();
                    })
                    .child(
                        div()
                            .id("scrollbar-thumb")
                            .absolute()
                            .top(px(thumb_top))
                            .right(px(4.0))
                            .w(px(6.0))
                            .h(px(thumb_h))
                            .rounded(px(3.0))
                            .bg(if dragging {
                                gpui::rgba(0xffffff8c)
                            } else {
                                gpui::rgba(0xffffff2e)
                            })
                            .hover(|s| s.bg(gpui::rgba(0xffffff7a)).w(px(8.0)).right(px(3.0))),
                    ),
            )
            .into_any_element()
    }
}

/// 卡带占位图标（统一线性风格）。
fn cartridge(size: f32) -> gpui::Svg {
    crate::icons::icon("cartridge", size).text_color(gpui::rgb(0x8a8f98))
}

/// 列表行：卡带图标 + 名称/meta + 收藏星 + 未识别胶囊。整行点击加载。
fn list_row(row: LibRow, is_cur: bool, weak: gpui::WeakEntity<EmuWindow>) -> AnyElement {
    let star_id = gpui::SharedString::from(format!("fav-{}", row.path.display()));
    let star_weak = weak.clone();
    let star_path = row.path.clone();
    let is_fav = row.favorite;
    let ctx_weak = weak.clone();
    let ctx_path = row.path.clone();

    div()
        .id(gpui::SharedString::from(format!("row-{}", row.path.display())))
        .w_full()
        .h(px(ROW_H))
        .flex()
        .items_center()
        .gap_3()
        .pl_2()
        .pr_4()
        .rounded(px(6.0))
        .when(is_cur, |s| s.bg(gpui::rgb(0x24272b)))
        .hover(|s| s.bg(gpui::rgb(HOVER)))
        .on_mouse_down(MouseButton::Right, move |e, _w, cx| {
            ctx_weak
                .update(cx, |this, cx| this.open_context_menu(ctx_path.clone(), e.position, cx))
                .ok();
        })
        // 可点击区域：图标 + 文本
        .child(
            div()
                .id(gpui::SharedString::from(format!("play-{}", row.path.display())))
                .flex()
                .items_center()
                .gap_3()
                .flex_1()
                .h_full()
                .cursor_pointer()
                .on_click({
                    let weak = weak.clone();
                    let path = row.path.clone();
                    move |_, _w, cx| {
                        weak.update(cx, |this, cx| this.load_rom_path(path.clone(), cx)).ok();
                    }
                })
                .child(cartridge(30.0))
                .child(
                    div()
                        .flex_1()
                        .flex()
                        .flex_col()
                        .gap_0p5()
                        .child(
                            div()
                                .text_size(px(14.0))
                                .font_weight(FontWeight::MEDIUM)
                                .text_color(gpui::rgb(TEXT))
                                .text_ellipsis()
                                .child(row.title.clone()),
                        )
                        .child(
                            div()
                                .text_size(px(12.0))
                                .text_color(gpui::rgb(TEXT_SECONDARY))
                                .text_ellipsis()
                                .child(row.meta.clone()),
                        ),
                ),
        )
        // 未识别胶囊
        .when(row.unknown, |s| {
            s.child(
                div()
                    .px_2()
                    .py_0p5()
                    .rounded(px(999.0))
                    .bg(gpui::rgb(0x2f2f2f))
                    .text_size(px(11.0))
                    .text_color(gpui::rgb(TEXT_SECONDARY))
                    .child("未识别"),
            )
        })
        // 收藏
        .child(
            div()
                .id(star_id)
                .w(px(26.0))
                .h(px(26.0))
                .flex()
                .items_center()
                .justify_center()
                .rounded(px(5.0))
                .cursor_pointer()
                .hover(|s| s.bg(gpui::rgb(0x343434)))
                .child(crate::icons::icon(
                    if is_fav { "star-filled" } else { "star" },
                    14.0,
                )
                .text_color(if is_fav {
                    gpui::rgb(ACCENT)
                } else {
                    gpui::rgb(0x5b5f66)
                }))
                .on_click(move |_, _w, cx| {
                    star_weak
                        .update(cx, |this, cx| this.toggle_favorite(Path::new(&star_path), cx))
                        .ok();
                }),
        )
        .into_any_element()
}

/// 网格卡片：封面占位 + 名称 + 收藏。
fn grid_card(row: LibRow, is_cur: bool, w: f32, weak: gpui::WeakEntity<EmuWindow>) -> AnyElement {
    let star_id = gpui::SharedString::from(format!("card-fav-{}", row.path.display()));
    let star_weak = weak.clone();
    let star_path = row.path.clone();
    let is_fav = row.favorite;
    let ctx_weak = weak.clone();
    let ctx_path = row.path.clone();

    div()
        .id(gpui::SharedString::from(format!("card-{}", row.path.display())))
        .w(px(w))
        .h_full()
        .flex()
        .flex_col()
        .rounded(px(8.0))
        .bg(gpui::rgb(BG_CARD))
        .overflow_hidden()
        .when(is_cur, |s| s.border_1().border_color(gpui::rgb(ACCENT)))
        .hover(|s| s.bg(gpui::rgb(0x262626)))
        .on_mouse_down(MouseButton::Right, move |e, _w, cx| {
            ctx_weak
                .update(cx, |this, cx| this.open_context_menu(ctx_path.clone(), e.position, cx))
                .ok();
        })
        // 封面区（点击开始游戏）
        .child(
            div()
                .id(gpui::SharedString::from(format!("card-play-{}", row.path.display())))
                .flex_1()
                .flex()
                .items_center()
                .justify_center()
                .cursor_pointer()
                .on_click({
                    let weak = weak.clone();
                    let path = row.path.clone();
                    move |_, _w, cx| {
                        weak.update(cx, |this, cx| this.load_rom_path(path.clone(), cx)).ok();
                    }
                })
                .child(cartridge(w * 0.42)),
        )
        // 底部：名称 + 收藏
        .child(
            div()
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .pb_2()
                .child(
                    div()
                        .flex_1()
                        .text_size(px(12.0))
                        .font_weight(FontWeight::MEDIUM)
                        .text_ellipsis()
                        .child(row.title.clone()),
                )
                .child(
                    div()
                        .id(star_id)
                        .w(px(20.0))
                        .h(px(20.0))
                        .flex()
                        .items_center()
                        .justify_center()
                        .rounded(px(4.0))
                        .cursor_pointer()
                        .child(crate::icons::icon(
                            if is_fav { "star-filled" } else { "star" },
                            12.0,
                        )
                        .text_color(if is_fav {
                            gpui::rgb(ACCENT)
                        } else {
                            gpui::rgb(0x5b5f66)
                        }))
                        .on_click(move |_, _w, cx| {
                            star_weak
                                .update(cx, |this, cx| {
                                    this.toggle_favorite(Path::new(&star_path), cx)
                                })
                                .ok();
                        }),
                ),
        )
        .into_any_element()
}

/// RGBA8 帧缓冲 → gpui 纹理（每帧重建，256×240 memcpy 成本可忽略）。
/// 注意：gpui RenderImage 内部按 RGBA→BGRA 转换上传，而模拟器帧缓冲是
/// 标准 RGB，因此这里预先交换 R/B 通道抵消一次转换（实测天空调色校准）。
pub fn make_render_image(rgba: &[u8]) -> Arc<RenderImage> {
    debug_assert_eq!(rgba.len(), FRAME_BYTES);
    let mut swapped = rgba.to_vec();
    for px_ in swapped.chunks_exact_mut(4) {
        px_.swap(0, 2);
    }
    let buf = RgbaImage::from_raw(256, 240, swapped).expect("frame size");
    Arc::new(RenderImage::new(vec![image::Frame::new(buf)]))
}

/// UI 轮询 worker 共享帧缓冲；有新帧或错误/角标变化则更新视图。
pub fn poll_frames(
    shared: &Arc<std::sync::Mutex<Shared>>,
    view: &mut EmuWindow,
    cx: &mut Context<EmuWindow>,
) {
    let (new_frame, error, badge, has_rom) = {
        let s = shared.lock().expect("shared poisoned");
        let frame = if s.dirty { Some(s.frame.clone()) } else { None };
        (frame, s.error.clone(), s.badge.clone(), s.has_rom)
    };
    // 角标：2 秒内显示，过期隐藏；显示状态变化才 notify。
    let wanted = badge
        .filter(|(_, t)| t.elapsed() < BADGE_DURATION)
        .map(|(text, _)| text);
    if wanted != view.badge_display {
        view.badge_display = wanted;
        cx.notify();
    }
    if has_rom != view.has_rom {
        view.has_rom = has_rom;
        cx.notify();
    }
    if new_frame.is_some() || error != view.error {
        view.error = error;
        if let Some(f) = new_frame {
            view.image = Some(make_render_image(&f));
        }
        cx.notify();
    }
}
