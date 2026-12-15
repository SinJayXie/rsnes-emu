//! rsnes-ui-gpui：GPUI 前端层。
//! 模块：app（入口/窗口）、views（主窗口视图）、emu_thread（模拟器 worker）、input（按键映射）。

// cdylib 产物在中文 Windows 下链接器 stdout 会产生噪音警告，非代码问题。
#![allow(linker_messages)]

pub mod app;
pub mod config;
pub mod emu_thread;
pub mod icons;
pub mod input;
pub mod rom_browser;
pub mod views;

#[cfg(test)]
mod tests {
    // 骨架冒烟测试：确认 crate 可编译可运行。
    #[test]
    fn skeleton_compiles() {
        assert!(true);
    }
}
