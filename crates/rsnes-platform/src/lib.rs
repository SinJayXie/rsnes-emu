//! rsnes-platform：平台抽象层。
//! audio_backend（cpal 音频输出）；后续接入 input_backend（gilrs 手柄）、time（高精度时钟）。

// cdylib 产物在中文 Windows 下链接器 stdout 会产生噪音警告，非代码问题。
#![allow(linker_messages)]

/// cpal 音频输出后端（SPSC 环形缓冲 + 输出流）。
pub mod audio_backend;

pub use audio_backend::{AudioBackend, AudioSink};

#[cfg(test)]
mod tests {
    // 骨架冒烟测试：确认 crate 可编译可运行。
    #[test]
    fn skeleton_compiles() {
        assert!(true);
    }
}
