//! NES 整机门面：组装 CPU + PPU + 总线与控制器，提供
//! [`Nes::load_rom`] / [`Nes::run_frame`] / [`Nes::set_button`]。
//!
//! 接线：卡带以 `Rc<RefCell<Cartridge>>` 在 PPU 与 CPU 总线间共享
//! （PPU 经 PpuBus 访问 CHR，CPU 经 mapper 访问 PRG/PRG RAM，两侧共享
//! 同一份 mapper 状态，如 CNROM 的 CHR bank 切换）。PPU 本体被移入
//! `CpuBus`，门面经 `bus.ppu()` 访问器驱动其时钟与取帧。

use crate::bus::{Button, CpuBus};
use crate::cartridge::{parse_ines, ParseError};
use crate::cpu::Cpu;
use crate::fds::FdsCart;
use crate::mapper::{Cartridge, Mapper};
use crate::ppu::Ppu;
use std::cell::RefCell;
use std::rc::Rc;

/// NTSC 一帧的 PPU 周期数 = 341 × 262 = 89342。
/// 硬件上奇数帧渲染使能时会跳 1 周期（实际 89341）；门面采用固定 89342
/// 的取整策略：每个 CPU step 产生 3n 个 PPU 时钟，超出帧末的部分记入
/// `carry` 并在下一帧开头补齐（不丢弃时间，帧长逐帧平均精确），
/// 两台机器执行路径相同，帧边界严格可复现。
const FRAME_PPU_CYCLES: u64 = 89342;

/// RGBA8 帧缓冲大小（256×240）。
const FRAME_BYTES: usize = 256 * 240 * 4;

/// 整机实例。CPU 持有总线，总线持有 PPU；帧缓冲在门面层暂存以便返回引用。
/// CPU（内嵌 PPU 的 ~246KB 帧缓冲）与帧缓冲均放堆上，避免调用方栈溢出。
pub struct Nes {
    cpu: Box<Cpu<CpuBus<Ppu>>>,
    buf: Box<[u8; FRAME_BYTES]>,
    /// 上一帧 CPU 超出帧末的 PPU 时钟欠账，下一帧补齐。
    carry: u64,
    /// 调试：$4032 读计数快照（fds_trace）。
    #[cfg(feature = "fds_trace")]
    dbg_prev_4032: u32,
    /// 调试：FDS irq true 计数快照（fds_trace）。
    #[cfg(feature = "fds_trace")]
    dbg_prev_irq_true: u32,
    /// 调试：byte_flag 快照（fds_trace）。
    #[cfg(feature = "fds_trace")]
    dbg_prev_byte_flag: bool,
}

impl Nes {
    /// 载入 iNES ROM 并构造整机（CPU 自动 reset 读复位向量）。
    pub fn load_rom(bytes: &[u8]) -> Result<Nes, ParseError> {
        let rom = parse_ines(bytes)?;
        let cart = Rc::new(RefCell::new(Cartridge::from_rom(rom)?));
        let ppu = Ppu::new(Rc::clone(&cart));
        let bus = CpuBus::with_ppu(cart, ppu);
        Ok(Nes {
            cpu: Box::new(Cpu::new(bus)),
            buf: Box::new([0; FRAME_BYTES]),
            carry: 0,
            #[cfg(feature = "fds_trace")]
            dbg_prev_4032: 0,
            #[cfg(feature = "fds_trace")]
            dbg_prev_irq_true: 0,
            #[cfg(feature = "fds_trace")]
            dbg_prev_byte_flag: false,
        })
    }

    /// 载入 FDS 磁碟镜像（原始 .fds 数据，多面按 65500 字节切分）与 FDS BIOS。
    pub fn load_fds(fds_data: &[u8], bios: &[u8]) -> Result<Nes, ParseError> {
        let cart = Rc::new(RefCell::new(Cartridge::Fds { cart: FdsCart::new(fds_data, bios)? }));
        let ppu = Ppu::new(Rc::clone(&cart));
        let bus = CpuBus::with_ppu(cart, ppu);
        Ok(Nes {
            cpu: Box::new(Cpu::new(bus)),
            buf: Box::new([0; FRAME_BYTES]),
            carry: 0,
            #[cfg(feature = "fds_trace")]
            dbg_prev_4032: 0,
            #[cfg(feature = "fds_trace")]
            dbg_prev_irq_true: 0,
            #[cfg(feature = "fds_trace")]
            dbg_prev_byte_flag: false,
        })
    }

    /// 跑完一帧，返回 RGBA8 帧缓冲引用（256×240×4）。
    ///
    /// 时序：CPU:PPU = 1:3。每个 CPU step 前把 PPU 的 NMI 线电平同步进 CPU
    ///（[`Cpu::set_nmi`] 内部做上升沿检测，见 cpu.rs 注释）；step 返回 n 个
    /// CPU 周期则 clock PPU 3n 次，累计到 89342 为止，超出部分留给下一帧补齐。
    pub fn run_frame(&mut self) -> &[u8; FRAME_BYTES] {
        let mut done = self.carry;
        self.carry = 0;
        while done < FRAME_PPU_CYCLES {
            let level = self.cpu.bus.ppu().nmi_line();
            self.cpu.set_nmi(level);
            let irq = self.cpu.bus.irq_line();
            self.cpu.set_irq(irq);
            #[cfg(any(feature = "fds_trace", feature = "apu_trace"))]
            let dbg_pc = self.cpu.pc;
            #[cfg(feature = "fds_trace")]
            let dbg_irq = self.cpu.bus.irq_line();
            let n = u64::from(self.cpu.step());
            #[cfg(feature = "fds_trace")]
            {
                // IRQ 电平变化：打印 PC 与 I 标志。
                let now = self.cpu.bus.irq_line();
                if now != dbg_irq {
                    eprintln!(
                        "irq {} -> {} @ PC {dbg_pc:04X} I={}",
                        dbg_irq as u8,
                        now as u8,
                        (self.cpu.p & 0x04 != 0) as u8
                    );
                }
                // 若本 step 读过 $4032，打印 step 前 PC 以定位 BIOS 轮询循环。
                let cnt = self.cpu.bus.dbg_4032_reads();
                if cnt != self.dbg_prev_4032 {
                    self.dbg_prev_4032 = cnt;
                    let v = self.cpu.bus.dbg_4032_value();
                    eprintln!("4032 read @ PC {dbg_pc:04X} val {v:02X}");
                }
                // FDS irq_line 为 true 的计数变化。
                let ic = self.cpu.bus.dbg_irq_true();
                if ic != self.dbg_prev_irq_true {
                    self.dbg_prev_irq_true = ic;
                    eprintln!("FDS irq TRUE #{ic} @ PC {dbg_pc:04X}");
                }
                // byte_flag 上升沿时的磁盘状态。
                let st = self.cpu.bus.dbg_state();
                if st.0 && !self.dbg_prev_byte_flag {
                    eprintln!("byte_flag risen @ PC {dbg_pc:04X} ctrl {:02X} timer {}", st.1, st.2 as u8);
                }
                self.dbg_prev_byte_flag = st.0;
            }
            #[cfg(feature = "apu_trace")]
            {
                if let Some(v) = self.cpu.bus.apu().last_4015_write.take() {
                    eprintln!("4015 w {v:02X} @ PC {dbg_pc:04X}");
                }
            }
            // APU/FDS 随 CPU 周期步进；DMC DMA 返回窃取周期需补时钟。
            let stall = u64::from(self.cpu.bus.clock_apu(n as u16));
            let mut c = (n + stall) * 3;
            if done + c > FRAME_PPU_CYCLES {
                self.carry = done + c - FRAME_PPU_CYCLES;
                c = FRAME_PPU_CYCLES - done;
            }
            for _ in 0..c {
                self.cpu.bus.ppu().clock();
            }
            done += c;
        }
        *self.buf = self.cpu.bus.ppu().take_frame_buffer();
        &self.buf
    }

    /// 设置音频输出采样率（应在第一次 run_frame 前调用）。
    pub fn set_audio_output_rate(&mut self, hz: f64) {
        self.cpu.bus.apu().set_output_rate(hz);
    }

    /// 设置输出音量（0.0-1.0）。
    pub fn set_volume(&mut self, v: f32) {
        self.cpu.bus.apu().set_volume(v);
    }

    /// 整机硬件 reset：CPU（SP 减 3、置 I、读复位向量）+ PPU（寄存器清零、
    /// 撤销 VBlank/NMI）+ APU（声道/帧计数器清零），帧周期欠账清零。
    /// 符合硬件语义：RAM 不清零，mapper/PRG RAM 保留。
    pub fn reset(&mut self) {
        self.cpu.bus.apu().reset();
        self.cpu.bus.ppu().reset();
        self.cpu.reset();
        self.carry = 0;
    }

    /// 取出 APU 混合后的输出样本（最多填满 out，返回实际数量）。
    pub fn take_audio_samples(&mut self, out: &mut [f32]) -> usize {
        self.cpu.bus.apu().take_samples(out)
    }

    /// 当前缓冲中的样本数。
    pub fn audio_samples_queued(&mut self) -> usize {
        self.cpu.bus.apu().samples_queued()
    }

    /// 注入手柄按键状态。player: 0/1（$4016/$4017）。
    pub fn set_button(&mut self, player: u8, button: Button, pressed: bool) {
        self.cpu.bus.set_button(player, button, pressed);
    }

    /// 电池存档 PRG RAM 内容（仅 battery 标志的卡带返回 Some，返回拷贝）。
    pub fn battery_ram(&self) -> Option<Vec<u8>> {
        self.cpu.bus.cart().borrow().battery_ram().map(|s| s.to_vec())
    }

    /// 回填电池存档 PRG RAM（ROM 载入后调用）。
    pub fn set_battery_ram(&mut self, data: &[u8]) -> Result<(), String> {
        self.cpu.bus.cart().borrow_mut().set_battery_ram(data)
    }

    /// 序列化整机状态（CPU/PPU/APU/总线/卡带/手柄），返回字节流。
    ///
    /// 格式：`RSNES\x01` 魔数 + ROM 身份指纹（PRG 长度/CHR 长度/CRC32）
    /// + 帧周期欠账 + CPU + 总线（RAM/手柄/APU/PPU/卡带）。
    /// 帧缓冲不存档（读档后一帧内重新渲染完整画面）。
    pub fn save_state(&mut self) -> Vec<u8> {
        let mut w = crate::savestate::StateWriter::new();
        w.write_slice(crate::savestate::STATE_MAGIC);
        let (prg_len, chr_len, crc) = self.cpu.bus.cart().borrow().identity();
        w.write_u32(prg_len);
        w.write_u32(chr_len);
        w.write_u32(crc);
        w.write_u64(self.carry);
        self.cpu.save_state(&mut w);
        self.cpu.bus.save_state(&mut w);
        w.finish()
    }

    /// 从存档恢复整机状态。
    ///
    /// 校验：魔数/版本、ROM 身份指纹（PRG/CHR 大小 + CRC32）、数据完整性。
    /// 失败返回 Err 且不破坏当前现场（读档前状态保持不变）。
    pub fn load_state(&mut self, bytes: &[u8]) -> Result<(), crate::savestate::StateError> {
        let mut r = crate::savestate::StateReader::new(bytes);
        let magic = r.read_slice(crate::savestate::STATE_MAGIC.len())?;
        if magic != crate::savestate::STATE_MAGIC {
            return Err(crate::savestate::StateError("魔数不匹配（不是 rsnes 存档）".into()));
        }
        let (prg_len, chr_len, crc) = (
            r.read_u32()?,
            r.read_u32()?,
            r.read_u32()?,
        );
        let cur = self.cpu.bus.cart().borrow().identity();
        if (prg_len, chr_len, crc) != cur {
            return Err(crate::savestate::StateError(format!(
                "ROM 不匹配：存档 PRG {prg_len}/CHR {chr_len}/CRC {crc:08X}，当前 PRG {}/CHR {}/CRC {:08X}",
                cur.0, cur.1, cur.2
            )));
        }
        let carry = r.read_u64()?;
        self.cpu.load_state(&mut r)?;
        self.cpu.bus.load_state(&mut r)?;
        self.carry = carry;
        Ok(())
    }

    /// 调试（pc_trace feature）：取 CPU 可变引用（jsr_log 等）。
    #[cfg(feature = "pc_trace")]
    pub fn dbg_cpu(&mut self) -> &mut crate::cpu::Cpu<CpuBus<Ppu>> {
        &mut self.cpu
    }

    /// 调试：palette RAM 快照。
    pub fn dbg_palette(&mut self) -> [u8; 32] {
        self.cpu.bus.ppu().dbg_palette()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 合成 NROM 测试 ROM：32K PRG + 8K CHR（图案填 0x55）。
    /// 程序：写调色板 $3F00-$3F1F = 0..$1F → 命名表 $2000-$23FF 全填 tile 1
    /// → $2001=$0A 开背景渲染（含左 8 列）→ $2000=$80 开 NMI → 死循环。
    /// NMI/IRQ 向量指向 RTI（$FFD0），复位向量 $8000。
    fn test_rom() -> Vec<u8> {
        let code: [u8; 69] = [
            0x78,                   // SEI
            0xD8,                   // CLD
            0xA9, 0x00,             // LDA #$00
            0x8D, 0x00, 0x20,       // STA $2000
            0x8D, 0x01, 0x20,       // STA $2001
            0xA9, 0x3F,             // LDA #$3F
            0x8D, 0x06, 0x20,       // STA $2006
            0xA9, 0x00,             // LDA #$00
            0x8D, 0x06, 0x20,       // STA $2006
            0xA2, 0x00,             // LDX #$00
            0x8A,                   // palloop: TXA
            0x8D, 0x07, 0x20,       // STA $2007
            0xE8,                   // INX
            0xE0, 0x20,             // CPX #$20
            0xD0, 0xF7,             // BNE palloop
            0xA9, 0x20,             // LDA #$20
            0x8D, 0x06, 0x20,       // STA $2006
            0xA9, 0x00,             // LDA #$00
            0x8D, 0x06, 0x20,       // STA $2006
            0xA2, 0x04,             // LDX #$04
            0xA0, 0x00,             // outer: LDY #$00
            0xA9, 0x01,             // ntloop: LDA #$01
            0x8D, 0x07, 0x20,       // STA $2007
            0x88,                   // DEY
            0xD0, 0xF8,             // BNE ntloop
            0xCA,                   // DEX
            0xD0, 0xF3,             // BNE outer
            0xA9, 0x0A,             // LDA #$0A（背景使能 + 左 8 列显示）
            0x8D, 0x01, 0x20,       // STA $2001
            0xA9, 0x80,             // LDA #$80（NMI 使能）
            0x8D, 0x00, 0x20,       // STA $2000
            0x4C, 0x42, 0x80,       // JMP $8042（自旋）
        ];
        let mut prg = vec![0u8; 32768];
        prg[..code.len()].copy_from_slice(&code);
        prg[0x7FD0] = 0x40; // RTI
        prg[0x7FFA] = 0xD0;
        prg[0x7FFB] = 0xFF; // NMI → $FFD0
        prg[0x7FFC] = 0x00;
        prg[0x7FFD] = 0x80; // Reset → $8000
        prg[0x7FFE] = 0xD0;
        prg[0x7FFF] = 0xFF; // IRQ/BRK → $FFD0
        let mut rom = vec![0x4E, 0x45, 0x53, 0x1A, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        rom.extend_from_slice(&prg);
        rom.extend_from_slice(&[0x55u8; 8192]);
        rom
    }

    #[test]
    fn load_rom_rejects_bad_header() {
        assert!(Nes::load_rom(&[0u8; 32]).is_err());
        assert!(Nes::load_rom(&test_rom()).is_ok());
    }

    /// 帧缓冲哈希（确定性测试用）。
    fn frame_hash(f: &[u8]) -> u64 {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        f.hash(&mut h);
        h.finish()
    }

    #[test]
    fn save_load_state_determinism() {
        let mut nes = Nes::load_rom(&test_rom()).unwrap();
        // 预热 60 帧（初始化 + NMI 稳定），存档，再跑 5 帧。
        for _ in 0..60 {
            nes.run_frame();
        }
        let state = nes.save_state();
        let hashes_a: Vec<u64> = (0..5).map(|_| frame_hash(nes.run_frame())).collect();
        // 读档回存档点，同样再跑 5 帧，帧哈希应逐帧一致。
        nes.load_state(&state).unwrap();
        let hashes_b: Vec<u64> = (0..5).map(|_| frame_hash(nes.run_frame())).collect();
        assert_eq!(hashes_a, hashes_b, "读档后帧序列应与存档点延续完全一致");
        // 二次存读档（存档点已前进）同样成立。
        let state2 = nes.save_state();
        let hashes_c: Vec<u64> = (0..5).map(|_| frame_hash(nes.run_frame())).collect();
        nes.load_state(&state2).unwrap();
        let hashes_d: Vec<u64> = (0..5).map(|_| frame_hash(nes.run_frame())).collect();
        assert_eq!(hashes_c, hashes_d);
    }

    #[test]
    fn load_state_rejects_mismatch() {
        let mut nes = Nes::load_rom(&test_rom()).unwrap();
        for _ in 0..30 {
            nes.run_frame();
        }
        let state = nes.save_state();
        // 坏魔数 / 截断。
        assert!(nes.load_state(b"XXXXX\x01").is_err());
        assert!(nes.load_state(&state[..state.len() - 1]).is_err());
        // ROM 不匹配（32K PRG 存档 vs 16K PRG ROM）。
        let mut rom16k = vec![0x4E, 0x45, 0x53, 0x1A, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        rom16k.resize(16 + 16384 + 8192, 0x55);
        let mut other = Nes::load_rom(&rom16k).unwrap();
        for _ in 0..30 {
            other.run_frame();
        }
        assert!(other.load_state(&state).is_err());
        // 失败不破坏现场：读档失败后再跑帧仍正常输出。
        let f = other.run_frame();
        assert!(f.iter().skip(3).step_by(4).all(|&a| a == 0xFF));
    }

    #[test]
    fn run_frame_returns_valid_buffer() {
        let mut nes = Nes::load_rom(&test_rom()).unwrap();
        let f = nes.run_frame();
        assert_eq!(f.len(), 256 * 240 * 4);
        // 所有像素 alpha = FF（渲染开/关两条路径都写满 4 字节）。
        assert!(f.iter().skip(3).step_by(4).all(|&a| a == 0xFF));
        // 第二帧起渲染已使能且程序初始化完成：颜色丰富（非单一纯色）。
        let f = nes.run_frame();
        let mut colors = std::collections::BTreeSet::new();
        for px in f.chunks_exact(4) {
            colors.insert([px[0], px[1], px[2]]);
        }
        assert!(colors.len() >= 3, "帧缓冲应包含多种颜色，实际 {}", colors.len());
        // 程序进入稳态后相邻帧逐字节一致。
        let f3 = nes.run_frame().to_vec();
        let f4 = nes.run_frame().to_vec();
        assert_eq!(f3, f4, "稳态帧应逐字节一致");
    }

    #[test]
    fn deterministic_two_instances_60_frames() {
        let mut a = Nes::load_rom(&test_rom()).unwrap();
        let mut b = Nes::load_rom(&test_rom()).unwrap();
        for frame in 0..60u32 {
            // 相同输入序列：A 键每 7 帧按一次，Start 在第 20 帧按下。
            let (a_btn, s_btn) = (frame % 7 == 0, frame == 20);
            a.set_button(0, Button::A, a_btn);
            a.set_button(0, Button::Start, s_btn);
            b.set_button(0, Button::A, a_btn);
            b.set_button(0, Button::Start, s_btn);
            assert_eq!(a.run_frame(), b.run_frame(), "第 {frame} 帧不一致");
        }
    }

    /// reset：相同历史的两台机器 reset 后帧序列应完全一致（确定性）。
    /// 注：RAM 不清零，reset 前多跑帧会导致后续状态不同（硬件语义如此）。
    #[test]
    fn reset_is_deterministic_and_keeps_ram() {
        let mut a = Nes::load_rom(&test_rom()).unwrap();
        let mut b = Nes::load_rom(&test_rom()).unwrap();
        for frame in 0..60u32 {
            a.set_button(0, Button::A, frame % 5 == 0);
            b.set_button(0, Button::A, frame % 5 == 0);
            a.run_frame();
            b.run_frame();
        }
        a.reset();
        let ha: Vec<u64> = (0..10).map(|_| frame_hash(a.run_frame())).collect();
        b.reset();
        let hb: Vec<u64> = (0..10).map(|_| frame_hash(b.run_frame())).collect();
        assert_eq!(ha, hb, "相同历史后 reset，帧序列应一致");
    }

    #[test]
    fn controller_bit_order_via_4016() {
        let mut nes = Nes::load_rom(&test_rom()).unwrap();
        nes.set_button(0, Button::B, true);
        nes.set_button(0, Button::Start, true);
        // 直接驱动总线（CPU 尚未运行，无干扰）：strobe 高→低锁存后移位输出。
        nes.cpu.bus.write(0x4016, 1);
        nes.cpu.bus.write(0x4016, 0);
        let bits: Vec<u8> = (0..8).map(|_| nes.cpu.bus.read(0x4016) & 1).collect();
        // 位序：A,B,Select,Start,Up,Down,Left,Right。
        assert_eq!(bits, vec![0, 1, 0, 1, 0, 0, 0, 0]);
        // 连读 8 次后返回 1。
        assert_eq!(nes.cpu.bus.read(0x4016) & 1, 1);
        // P2 走 $4017。
        nes.set_button(1, Button::Right, true);
        nes.cpu.bus.write(0x4016, 1);
        nes.cpu.bus.write(0x4016, 0);
        for _ in 0..7 {
            assert_eq!(nes.cpu.bus.read(0x4017) & 1, 0);
        }
        assert_eq!(nes.cpu.bus.read(0x4017) & 1, 1); // Right
    }
}
