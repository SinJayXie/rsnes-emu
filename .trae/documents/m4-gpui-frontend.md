# M4 计划：GPUI 基础前端（主窗口 / 游戏渲染 / 文件打开 / 按键映射）

## Context

M1+M2 核心层已完成（6502 CPU + 逐像素 PPU + Mapper 0/2/3，87 测试全绿），headless 已用超级玛丽 ROM 实测渲染正确。但 `rsnes-ui-gpui` 仍是空骨架，无法交互验证。本里程碑（dev.md M4）交付可运行的桌面窗口：加载 ROM、60fps 渲染、手柄按键操作。Shader 滤镜属 M5、音频属 M3，均不在本期。

## 关键调研结论（docs.rs gpui 0.2.2 已核实）

- crates.io `gpui = 0.2.2` 为 Zed 官方发行版（gpui-ce 线），Windows 后端 Win32+DirectWrite，纯 Rust，无需额外 feature
- 入口：`Application::new().run(|cx| ...)`、`cx.open_window(WindowOptions, build_root_view)`
- 帧纹理：`RenderImage::new(vec![image::Frame::new(RgbaImage)])`，经 `img(Arc<RenderImage>)` 渲染；每帧重建 `Arc<RenderImage>` 是官方认可最简路径（256×240 memcpy 成本可忽略）
- 文件对话框：`cx.prompt_for_paths(PathPromptOptions)` 异步（无扩展名过滤，加载后靠 ParseError 校验）
- 按键：游戏键用 `div().track_focus().on_key_down/up(Keystroke)`（需按住状态，不用 Action）；Ctrl+O 用 `actions!` + `KeyBinding`
- **`Nes` 非 Send**（Rc<RefCell<Cartridge>>）：必须在 worker 线程内 `load_rom`，Nes 终生留在该线程

## 实现

### 1. 依赖（crates/rsnes-ui-gpui/Cargo.toml）

```toml
[dependencies]
gpui = "=0.2.2"
image = { version = "0.25", default-features = false }
rsnes-core = { path = "../rsnes-core" }

[[bin]]
name = "rsnes-emu"
path = "src/bin/rsnes-emu.rs"
```

保留 `[lib] crate-type = ["rlib","cdylib"]`。gpui 版本钉死。

### 2. 文件布局

| 文件 | 内容 |
|---|---|
| `src/bin/rsnes-emu.rs` | `main()` 调 `rsnes_ui_gpui::app::run_app()` |
| `src/app.rs` | `run_app()`：Application 入口、key binding、open_window（最小 512×480）；UI 轮询循环（`cx.spawn` + 8ms timer，dirty 则重建 RenderImage + `cx.notify`） |
| `src/emu_thread.rs` | `EmuCommand{LoadRom(Vec<u8>), SetButton(Button,bool), Pause(bool), Quit}` mpsc；`Arc<Mutex<Shared>>{frame:[u8;245760], dirty, status}`；worker 线程状态机 Idle/Running/Paused，Running 时 `run_frame()` → 写 shared → 处理命令 → sleep 16.64ms |
| `src/input.rs` | `key_to_button(&str) -> Option<Button>`：方向键 / z=A / x=B / enter=Start / shift=Select |
| `src/views.rs` | `EmuWindow`（impl Render）：根 div `track_focus` + `on_key_down/up` 发 SetButton 命令；Ctrl+O → prompt_for_paths → fs::read → LoadRom；渲染 `img().size_full()`；无 ROM 显示提示 |
| `src/lib.rs` | 增加 `pub mod app; emu_thread; input;` |

### 3. 线程设计

std::thread + 共享内存（不依赖 gpui AsyncApp 深度特性）：worker 独占 `Option<Nes>`；UI 侧轮询 shared.dirty。UI 轮询循环中 `cx.update` 失败即退出。

## 验证

1. `cargo build -p rsnes-ui-gpui`（验证 gpui MSVC 编译，记录首次拉取 ~200 传递依赖耗时）
2. `cargo test --workspace`（保留现有测试 + input 映射单测）
3. `cargo run -p rsnes-ui-gpui --bin rsnes-emu` → Ctrl+O 选 `d:\rsnes-emu\rom\超级玛丽1.nes` → 标题画面显示，方向键/Z/X/Enter/Shift 可操作
4. 坏文件 → 状态栏显示 ParseError

## 风险

- 非整数缩放可能轻微模糊（0.2.2 无公开 nearest 开关）→ M4 接受，M5 shader 解决
- 无音频时钟，sleep 近似 60Hz 可能偶有抖动 → M3 接音频后改音频驱动
- 画面若上下颠倒 → worker 拷帧时翻转行序（一次性修复点）
