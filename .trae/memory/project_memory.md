# rsnes-emu 项目记忆

## 项目状态
- M1+M2（init-nes-core-m1m2 spec）：全部完成。6502 CPU + 逐像素 PPU + Mapper 0/2/3，超级玛丽 NROM headless 实测渲染正确。
- M4（GPUI 前端）：2026-11-06 完成。`rsnes-ui-gpui` crate + `rsnes-emu` bin：GPUI 窗口、60fps 渲染、Ctrl+O 文件对话框、按键映射（方向键/Z=A/X=B/Enter=Start/Shift=Select/Esc=暂停/Ctrl+Q=退出）。支持 CLI 参数 `rsnes-emu.exe <rom>` 启动即加载。
- 待做：M3（音频）、M5（Shader 滤镜）、M6（存档/倒带/金手指/调试器）、M7（性能优化，当前 release 单帧 0.939ms 超红线 3 倍）、扩展 Mapper（MMC1/MMC3）。

## 关键技术事实（勿重复踩坑）
- `Nes` 含 `Rc<RefCell<Cartridge>>` **不可 Send**：必须在 worker 线程内 `Nes::load_rom`，Nes 终生留在线程；UI 只传 `Vec<u8>` ROM 字节、经 `Arc<Mutex<Shared>>` 收帧。
- gpui 0.2.2（crates.io，Zed 官方发行）Windows 可直接编译。**RenderImage 内部做 RGBA→BGRA 转换**，模拟器标准 RGB 帧须先交换 R/B 通道再构造 `image::Frame`，否则颜色反转。
- gpui 文件对话框 `cx.prompt_for_paths(PathPromptOptions)` 无扩展名过滤；`PathPromptOptions` 的 `window_bounds` 字段是 `Option<WindowBounds>`；`Context::new` 需导入 `AppContext` trait；`.rounded(px)` 需参数。
- debug 构建 PPU 帧缓冲大数组会栈溢出：worker/UI 线程需 16MB 栈（headless 与 emu worker 均如此）。
- Trae shell 每条命令结束后会终止其子进程：GUI 进程须用 `run_in_background` 启动才能存活。
- Windows 会话截屏：`CopyFromScreen` 可能被拒（handle invalid）；对指定窗口用 user32 `PrintWindow(hwnd, hdc, 2)` 可行。
- 本机 cargo 镜像 registry：`cargo search` 需加 `--registry crates-io`。

## 验证方式
- GUI 截图验证：后台启动 → PrintWindow 抓窗口 → Read PNG 目检。
- headless：`cargo run --release -p rsnes-core --example headless -- <rom> [frames] [out.png]`。
- 测试 ROM fixture（nestest 等）仍未提供，rom_regression 测试缺 ROM 自动 skip。
