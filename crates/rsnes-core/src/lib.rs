//! rsnes-core：NES 模拟核心层。纯 std 实现，无 UI / 系统调用依赖。
//!
//! 模块划分：
//! - [`cartridge`]：iNES / NES 2.0 ROM 头解析
//! - [`mapper`]：卡带映射（Mapper trait + Mapper 0/2/3 静态分发）
//! - [`bus`]：CPU 内存总线（RAM、PPU 寄存器、OAM DMA、控制器、开放总线）
//! - [`ppu_bus`]：PPU 显存总线（VRAM 镜像、palette RAM）
//! - [`ppu`]：逐像素 2C02 PPU（帧结构、渲染流水线、调色板合成）

// cdylib 产物在中文 Windows 下链接器 stdout 会产生噪音警告，非代码问题。
#![allow(linker_messages)]

pub mod apu;
pub mod bus;
pub mod cartridge;
pub mod cpu;
pub mod fds;
pub mod mapper;
pub mod nes;
pub mod png;
pub mod ppu;
pub mod ppu_bus;
pub mod savestate;

pub use apu::Apu;
pub use bus::{Button, CpuBus, CpuMem, NullPpu, PpuRegs};
pub use cpu::Cpu;
pub use cartridge::{parse_ines, Mirroring, ParseError, RomImage};
pub use fds::{FdsAudio, FdsCart, FdsDisk};
pub use mapper::{Cartridge, Mapper};
pub use nes::Nes;
pub use ppu::Ppu;
pub use ppu_bus::PpuBus;
