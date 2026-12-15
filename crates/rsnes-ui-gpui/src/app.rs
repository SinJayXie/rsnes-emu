//! 应用入口：窗口创建、按键绑定、帧轮询循环。

use std::sync::Arc;
use std::time::Duration;

use gpui::{
    bounds, px, size, App, Application, AppContext, KeyBinding, TitlebarOptions, WindowBounds,
    WindowOptions,
};

use crate::emu_thread::{spawn_emu, EmuCommand, Shared};
use crate::views::{
    poll_frames, EmuWindow, LoadSlot, OpenRom, QuitApp, Reset, SaveSlot, SlotNext, SlotPrev,
    ToggleFullscreen,
};

/// GPUI 应用主入口（可选命令行参数：启动即加载的 ROM 路径）。
pub fn run_app() {
    run_app_with_rom(std::env::args().nth(1));
}

pub fn run_app_with_rom(rom_path: Option<String>) {
    Application::new()
        .with_assets(crate::icons::Icons)
        .run(|cx: &mut App| {
        cx.bind_keys([
            KeyBinding::new("ctrl-o", OpenRom, None),
            KeyBinding::new("ctrl-q", QuitApp, None),
            KeyBinding::new("f5", SaveSlot, None),
            KeyBinding::new("f8", LoadSlot, None),
            KeyBinding::new("f6", SlotPrev, None),
            KeyBinding::new("f7", SlotNext, None),
            KeyBinding::new("ctrl-r", Reset, None),
            KeyBinding::new("f11", ToggleFullscreen, None),
        ]);

        let worker = spawn_emu();
        let shared: Arc<std::sync::Mutex<Shared>> = worker.shared.clone();

        // CLI 传入 ROM 路径：启动即加载（便于自动化验证与快速进入游戏）。
        if let Some(path) = rom_path {
            let tx = worker.tx.clone();
            let path = std::path::PathBuf::from(path);
            cx.spawn(async move |_| match std::fs::read(&path) {
                Ok(bytes) => {
                    let _ = tx.send(EmuCommand::LoadRom { data: bytes, path: Some(path) });
                }
                Err(e) => eprintln!("读取 ROM 失败: {e}"),
            })
            .detach();
        }

        let window = cx
            .open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds(
                        gpui::point(px(100.0), px(80.0)),
                        size(px(768.0), px(720.0)),
                    ))),
                    window_min_size: Some(size(px(512.0), px(480.0))),
                    titlebar: Some(TitlebarOptions {
                        title: Some("rsnes 模拟器".into()),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
                |_window, cx| cx.new(|cx| EmuWindow::new(worker, cx)),
            )
            .expect("open window");

        // UI 轮询循环：8ms 一次检查 worker dirty 帧，有新帧则刷纹理并 notify。
        cx.spawn(async move |cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(8))
                    .await;
                let ok = window.update(cx, |view: &mut EmuWindow, _window, cx| {
                    poll_frames(&shared, view, cx);
                });
                if ok.is_err() {
                    break; // 窗口/应用已关闭
                }
            }
        })
        .detach();
    });
}
