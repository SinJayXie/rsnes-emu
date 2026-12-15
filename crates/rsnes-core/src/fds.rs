//! FDS 磁碟系统（RP2C33）：波表音频声道 + 磁碟寄存器 + 磁碟数据。
//!
//! 寄存器布局（dev.md 第三章 + NesDev FDS 规格）：
//! - $4020/$4021 IRQ 计时器低/高（15 位减计数，每 149.7 CPU 周期减 1）
//! - $4022 IRQ 使能（D0 重复模式，D1 计时器 IRQ 使能）
//! - $4023 寄存器使能（D0 磁碟寄存器，D1 音频寄存器）
//! - $4024 磁碟数据写；$4025 磁碟控制（D0 马达，D1 传输复位，
//!   D3 传输 IRQ 使能，D7 读取使能）；$4026 I/O 端口
//! - $4030 读 IRQ 标志（bit0，读清除）；$4031 读磁碟数据；
//!   $4032 磁碟状态（0 = 在位且就绪）；$4033 电池状态（0x80 = 正常）
//! - $4040-$407F 波表 RAM（64×6bit）；$4080 音量包络（D7 停止，D5-0 音量）；
//!   $4082/$4083 波频率（12 位）；$4084 调制包络（D7 停止，D5-0 增益）；
//!   $4085 调制位置；$4086/$4087 调制频率（12 位）；$4088 调制表写；
//!   $4089 主音量（D5-0 低 2 位有效）+ D7 波表写使能；$408A 包络速度；
//!   $4090-$4093 读包络/调制状态
//!
//! 磁碟按字节粒度模拟（常数与位义对齐 Nestopia NstFds.cpp）：
//! 每字节 148 CPU 周期，马达启动 178340 周期，回卷 240759 周期，
//! 首圈 gap 4915 字节、后续圈 120 字节（gap 字节不置传输标志）。

use crate::cartridge::{Mirroring, ParseError};
use crate::mapper::Mapper;

/// 磁碟字节传输间隔（CPU 周期）。
const CLK_BYTE: u32 = 148;
/// 马达启动旋转等待（CPU 周期，≈0.1 秒）。
const CLK_MOTOR: u32 = 178_340;
/// 面尾回卷等待（CPU 周期，≈0.134 秒）。
const CLK_REWIND: u32 = 240_759;
/// 首圈 gap 字节数（磁盘起始空白区，Nestopia BYTES_GAP_INIT）。
const GAP_INIT: u32 = 4_795;
/// 后续圈 gap 字节数。
const GAP_NEXT: u32 = 120;
/// 单面磁碟数据大小。
const SIDE_SIZE: usize = 65500;

/// FDS 波表音频声道（dev.md 3.3/3.4 算法）。
#[derive(Debug)]
pub struct FdsAudio {
    /// 波表 RAM（64 × 6bit）。
    wave_ram: [u8; 64],
    /// 调制表（32 × 6bit 有符号，范围 -32..31）。
    mod_table: [i8; 32],
    /// 调制表写指针。
    mod_write_pos: usize,

    // 音量包络
    vol_gain: u8,
    vol_halt: bool,
    vol_timer: u32,

    // 调制包络
    mod_gain: u8,
    mod_halt: bool,
    mod_timer: u32,

    /// 包络速度寄存器（$408A）。
    env_speed: u8,

    wave_freq: u16,
    /// 波累加器：20 位，高 6 位为波表索引。
    wave_acc: u32,
    mod_freq: u16,
    /// 调制累加器：16 位，高 5 位为调制表索引。
    mod_acc: u16,
    mod_pos: u8,

    master_vol: u8,
    /// 波表写使能（$4089 D7）：置位时暂停波形输出。
    wave_wren: bool,
    /// 音频寄存器使能（$4023 D1）。
    enabled: bool,
}

impl FdsAudio {
    pub fn new() -> Self {
        Self {
            wave_ram: [0; 64],
            mod_table: [0; 32],
            mod_write_pos: 0,
            vol_gain: 0,
            vol_halt: true,
            vol_timer: 0,
            mod_gain: 0,
            mod_halt: true,
            mod_timer: 0,
            env_speed: 0xFF,
            wave_freq: 0,
            wave_acc: 0,
            mod_freq: 0,
            mod_acc: 0,
            mod_pos: 0,
            master_vol: 0,
            wave_wren: false,
            enabled: false,
        }
    }

    /// 音频寄存器写（$4040-$4093）。
    pub fn write(&mut self, addr: u16, val: u8) {
        match addr {
            0x4040..=0x407F => {
                if self.wave_wren {
                    self.wave_ram[(addr & 0x3F) as usize] = val & 0x3F;
                }
            }
            0x4080 => {
                self.vol_halt = val & 0x80 != 0;
                self.vol_gain = val & 0x3F;
            }
            0x4082 => self.wave_freq = (self.wave_freq & 0xFF00) | val as u16,
            0x4083 => {
                self.wave_freq = (self.wave_freq & 0x00FF) | ((val as u16 & 0x0F) << 8);
                if val & 0x80 != 0 {
                    self.wave_acc = 0;
                }
                if val & 0x40 != 0 {
                    self.mod_pos = 0;
                    self.mod_acc = 0;
                }
            }
            0x4084 => {
                self.mod_halt = val & 0x80 != 0;
                self.mod_gain = val & 0x3F;
            }
            0x4085 => self.mod_pos = val & 0x3F,
            0x4086 => self.mod_freq = (self.mod_freq & 0xFF00) | val as u16,
            0x4087 => {
                self.mod_freq = (self.mod_freq & 0x00FF) | ((val as u16 & 0x0F) << 8);
                if val & 0x80 != 0 {
                    self.mod_acc = 0;
                }
            }
            0x4088 => {
                // 调制表写：仅在调制包络停止时允许，每写 1 项指针推进。
                if self.mod_halt {
                    let v = (val & 0x3F) as i8;
                    self.mod_table[self.mod_write_pos & 31] = if v < 32 { v } else { v - 64 };
                    self.mod_write_pos = (self.mod_write_pos + 1) & 31;
                }
            }
            0x4089 => {
                self.master_vol = val & 3;
                self.wave_wren = val & 0x80 != 0;
            }
            0x408A => {
                self.env_speed = val & 0x3F;
                self.vol_timer = 0;
                self.mod_timer = 0;
            }
            _ => {}
        }
    }

    /// 音频寄存器读（$4090-$4093）。
    pub fn read(&self, addr: u16) -> u8 {
        match addr {
            0x4090 => self.vol_gain,
            0x4091 => self.mod_gain,
            0x4092 => self.mod_table[self.mod_pos as usize & 31] as u8 & 0x30,
            0x4093 => self.mod_table[self.mod_pos as usize & 31] as u8 & 0x0F,
            _ => 0,
        }
    }

    /// 推进 1 个 CPU 周期，返回归一化输出（-1.0..1.0）。
    pub fn clock_cycle(&mut self) -> f32 {
        if !self.enabled {
            return 0.0;
        }
        // 包络衰减（dev.md 3.3.2：线性衰减与保持模式）。
        let speed = self.env_speed;
        if speed != 0 && speed != 0x3F {
            if !self.vol_halt {
                self.vol_timer += 1;
                let period = 8 * (u32::from(speed) + 1);
                if self.vol_timer >= period {
                    self.vol_timer = 0;
                    if self.vol_gain > 0 {
                        self.vol_gain -= 1;
                    }
                }
            }
            if !self.mod_halt {
                self.mod_timer += 1;
                let period = 16 * (u32::from(speed) + 1);
                if self.mod_timer >= period {
                    self.mod_timer = 0;
                    if self.mod_gain > 0 {
                        self.mod_gain -= 1;
                    }
                }
            }
        }

        // 调制累加器：每 16 CPU 周期累加一次（dev.md 3.4.1）。
        let mut mod_offset: i8 = 0;
        if self.mod_freq > 0 {
            // 用 sub-cycle 计数器近似：每周期累加 freq/16 的小数粒度。
            // 简化为按 16 周期分频调用本函数外部批处理——此处每周期步进：
            // 实际实现：以 4 位小数放大（freq << 4 / 16 = freq / 4）每周期累加。
            self.mod_acc = self.mod_acc.wrapping_add(self.mod_freq / 16);
            let idx = ((self.mod_acc >> 11) & 0x1F) as usize;
            mod_offset = self.mod_table[idx];
        }

        // 波累加器：20 位 NCO（dev.md 3.3.1），频率受调制偏移缩放（3.4.2）。
        let mut eff = u32::from(self.wave_freq);
        if mod_offset != 0 && self.mod_gain > 0 {
            let m = mod_offset.unsigned_abs() as u32;
            let delta = (u32::from(self.wave_freq) * m * u32::from(self.mod_gain)) >> 6;
            eff = if mod_offset < 0 {
                eff.saturating_sub(delta)
            } else {
                eff.saturating_add(delta)
            };
        }
        if !self.wave_wren {
            self.wave_acc = (self.wave_acc + eff) & 0xFFFFF;
        }
        let sample = i16::from(self.wave_ram[(self.wave_acc >> 14) as usize]) - 32;

        // 归一化输出。
        let vol = f32::from(self.vol_gain.min(32)) / 32.0;
        let master = f32::from(self.master_vol.max(1)) / 3.0;
        f32::from(sample) / 32.0 * vol * master
    }
}

impl Default for FdsAudio {
    fn default() -> Self {
        Self::new()
    }
}

/// FDS 磁碟：寄存器、IRQ 计时器、磁头与传输状态机（对齐 Nestopia 语义）。
#[derive(Debug)]
pub struct FdsDisk {
    /// 各面原始数据（每面 65500 字节）。
    sides: Vec<Vec<u8>>,
    current_side: usize,
    /// 面内数据位置（0..65500）。
    data_pos: usize,

    // IRQ 计时器（15 位减计数，每 CPU 周期 tick，周期 = latch+1）。
    timer_latch: u16,
    timer_count: u16,
    timer_enabled: bool,
    timer_repeat: bool,
    /// $4030 bit0：计时器 IRQ 挂起（$4030 读 / $4022 关使能清除）。
    timer_pending: bool,

    /// $4023 bit0：磁盘寄存器总使能。
    regs_enabled: bool,
    /// $4025 锁存值（bit0 马达开、bit1 停止、bit2 读模式、bit7 字节 IRQ）。
    ctrl: u8,

    // 磁碟驱动状态机（对齐 Nestopia Drive::Advance）。
    /// 剩余倒计时（旋转/回卷/字节间隔）；0 = 本周期触发 Advance。
    drive_count: u32,
    /// 磁头位置（Nestopia headPos）：0 = 未在扫描位（旋转/空闲），
    /// ≥1 = 逐字节扫描中，>68000 触发回卷。
    head_pos: u32,
    /// 当前块剩余字节计数（含 2 个 CRC 槽位；0xFFFF = 未知/无块结构）。
    block_len: u32,
    /// 剩余 gap 字节数（gap 期间不置传输标志，块间插入）。
    gap: u32,
    /// 驱动未就绪（$4032 bit1 锁存：关马达/回卷置位，扫描开始清除）。
    unready: bool,
    /// $4031 数据寄存器（最近一个就绪字节）。
    in_byte: u8,
    /// $4024 写锁存（写盘模式下的写入字节）。
    out_byte: u8,
    /// $4030 bit1：字节传输标志（$4030/$4031 读清除；仅 bit7 使能时置位）。
    byte_flag: bool,
}

/// 块长度未知标记（Nestopia LENGTH_UNKNOWN）。
const LEN_UNKNOWN: u32 = 0xFFFF;
/// 磁头位置上限（Nestopia MAX_SIDE_SIZE）。
const MAX_SIDE_SIZE: u32 = 68_000;
/// 各块类型的数据长度（不含标记与 2 个 CRC 槽位）。
/// 注意 Nestopia 命名：BLOCK_VOLUME=1（磁盘信息块，55 数据字节）、
/// BLOCK_HEADER=3（文件头块，15 数据字节）。
const LENGTH_INFO_BLOCK: u32 = 55; // 块 1：磁盘信息（0x01）
const LENGTH_FILE_HEADER: u32 = 15; // 块 3：文件头（0x03）
const LENGTH_COUNT: u32 = 1; // 块 2：文件数（0x02）

impl FdsDisk {
    pub fn new(sides: Vec<Vec<u8>>) -> Self {
        Self {
            sides,
            current_side: 0,
            data_pos: 0,
            timer_latch: 0,
            timer_count: 0,
            timer_enabled: false,
            timer_repeat: false,
            timer_pending: false,
            regs_enabled: false,
            ctrl: 0,
            drive_count: 0,
            head_pos: 0,
            block_len: 0,
            gap: 0,
            unready: true,
            in_byte: 0x00,
            out_byte: 0x00,
            byte_flag: false,
        }
    }

    pub fn side_count(&self) -> usize {
        self.sides.len()
    }

    /// 寄存器使能（$4023 由 FdsCart 分发：D0 → 磁碟，D1 → 音频）。
    pub fn set_regs_enabled(&mut self, on: bool) {
        #[cfg(feature = "fds_trace")]
        eprintln!("FDS $4023 = {:02X}", if on { 1 } else { 0 });
        self.regs_enabled = on;
        if !on {
            // Nestopia DisableIRQ：关使能同时清计时器 IRQ。
            self.timer_enabled = false;
            self.timer_pending = false;
        }
    }

    /// 磁碟寄存器写（$4020-$4026）。
    pub fn write(&mut self, addr: u16, val: u8) {
        #[cfg(feature = "fds_trace")]
        eprintln!("FDS w {addr:04X} {val:02X}");
        if !self.regs_enabled {
            return;
        }
        match addr {
            0x4020 => {
                // 只写 latch，不改当前计数（Nestopia 语义）。
                self.timer_latch = (self.timer_latch & 0xFF00) | u16::from(val) & 0x7FFF;
            }
            0x4021 => {
                self.timer_latch = (self.timer_latch & 0x00FF) | ((u16::from(val) & 0x7F) << 8);
            }
            0x4022 => {
                // bit0 = 重复；bit1 = 计时器 IRQ 使能；写时重载计数并清挂起。
                self.timer_repeat = val & 1 != 0;
                self.timer_enabled = val & 2 != 0;
                self.timer_count = self.timer_latch;
                self.timer_pending = false;
            }
            0x4024 => {
                // 写盘数据：锁存写入字节并清除字节传输标志。
                self.out_byte = val;
                self.byte_flag = false;
            }
            0x4025 => {
                // Nestopia：bit0=马达开、bit1=停止（禁新扫描）、bit2=读模式、
                // bit3=镜像、bit6=I/O 模式、bit7=每字节 IRQ。
                // Adapter::Write：bit7=0 时清除字节传输标志（保留计时器挂起）。
                self.ctrl = val;
                if val & 0x80 == 0 {
                    self.byte_flag = false;
                }
                if val & 1 == 0 {
                    // 马达关：计数清零、置未就绪（磁头/数据位置保留）。
                    self.drive_count = 0;
                    self.unready = true;
                } else if val & 2 == 0 && self.drive_count == 0 {
                    // 从空闲启动旋转（扫描起点在旋转结束时设定）。
                    self.drive_count = CLK_MOTOR;
                    self.head_pos = 0;
                }
            }
            _ => {}
        }
    }

    /// 磁碟寄存器读（$4030-$4033）。
    pub fn read(&mut self, addr: u16) -> u8 {
        #[cfg(feature = "fds_trace")]
        eprintln!("FDS r {addr:04X}");
        match addr {
            0x4030 => {
                // bit0 = 计时器 IRQ 挂起；bit1 = 字节传输标志；
                // bit3 = 镜像。读清除两个标志（Nestopia 语义）。
                let mut v = 0u8;
                if self.timer_pending {
                    v |= 1;
                }
                if self.byte_flag {
                    v |= 2;
                }
                v |= (self.ctrl >> 3 & 1) << 3;
                self.timer_pending = false;
                self.byte_flag = false;
                v
            }
            0x4031 => {
                // 读数据寄存器，仅清字节传输标志（保留计时器挂起）。
                self.byte_flag = false;
                self.in_byte
            }
            0x4032 => {
                // bit0=盘 ejected(0=在位)、bit1=未就绪锁存 ∨ ctrl bit1(停止)、
                // bit2=写保护(0)、bit6=开放总线恒 1（Nestopia Peek_4032）。
                let mut v = 0x40u8;
                if self.unready || self.ctrl & 2 != 0 {
                    v |= 2;
                }
                v
            }
            0x4033 => 0x80, // 电池电压正常（$4026 bit7 回读，简化恒 1）
            _ => 0x00,
        }
    }

    /// IRQ 输出电平（计时器 IRQ 挂起 ∨ 字节 IRQ）。
    pub fn irq_line(&self) -> bool {
        self.timer_pending || (self.byte_flag && self.ctrl & 0x80 != 0)
    }

    /// 推进 n 个 CPU 周期（计时器每周期 tick，驱动状态机逐周期推进）。
    pub fn clock_cpu(&mut self, cycles: u32) {
        for _ in 0..cycles {
            // IRQ 计时器：15 位减计数，到 0 重载并置挂起。
            if self.timer_enabled {
                if self.timer_count == 0 {
                    self.timer_pending = true;
                    self.timer_count = self.timer_latch;
                    if !self.timer_repeat {
                        self.timer_enabled = false;
                    }
                } else {
                    self.timer_count -= 1;
                }
            }

            // 磁碟驱动状态机：仅在 count 递减到 0 的瞬间触发一次 Advance；
            // count==0 表示空闲（Nestopia Clock(): !count || --count）。
            if self.drive_count == 0 {
                continue;
            }
            self.drive_count -= 1;
            if self.drive_count > 0 {
                continue;
            }
            self.advance();
        }
    }

    /// 置字节传输标志（仅 $4025 bit7 使能时，Nestopia timer |= irq>>6）。
    fn set_transfered(&mut self) {
        if self.ctrl & 0x80 != 0 {
            self.byte_flag = true;
        }
    }

    /// 计数到期的一次驱动步进（Nestopia Drive::Advance 逐分支对齐）。
    fn advance(&mut self) {
        #[cfg(feature = "fds_trace")]
        let trace_head = self.head_pos < 3 || self.head_pos > 68_000;
        #[cfg(feature = "fds_trace")]
        if trace_head {
            eprintln!(
                "FDS adv hp {} dp {} blk {} gap {} ctrl {:02X} cnt {}",
                self.head_pos, self.data_pos, self.block_len, self.gap, self.ctrl, self.drive_count
            );
        }
        let side_len = self.sides[self.current_side].len();
        // 字节路径：磁头在扫描位且未到面尾。
        if self.head_pos.wrapping_sub(1) < MAX_SIDE_SIZE && self.data_pos < side_len {
            self.head_pos += 1;
            self.drive_count = CLK_BYTE;
            if self.ctrl & 0x04 != 0 {
                // 读模式。
                if self.gap == 0 {
                    self.advance_read_byte();
                } else {
                    // gap：递减，到 0 时按块标记设定块长（不置传输标志）。
                    self.gap -= 1;
                    if self.gap == 0 {
                        let s = &self.sides[self.current_side];
                        match s[self.data_pos] {
                            0x01 => self.block_len = LENGTH_INFO_BLOCK + 3,
                            0x02 => self.block_len = LENGTH_COUNT + 3,
                            0x03 => self.block_len = LENGTH_FILE_HEADER + 3,
                            0x04 => {
                                // 数据块长度记录在标记前两字节（小端）。
                                self.block_len =
                                    (u32::from(s[self.data_pos - 2]) << 8 | u32::from(s[self.data_pos - 3])) + 3;
                            }
                            _ => self.gap = 1, // 非标记字节：继续扫描
                        }
                        #[cfg(feature = "fds_trace")]
                        if self.gap == 0 {
                            eprintln!("FDS marker @ {} -> blk {}", self.data_pos, self.block_len);
                        }
                    }
                    if self.ctrl & 0x40 != 0 {
                        // I/O 模式：gap 期间无传输标志、无 IRQ。
                        return;
                    }
                    self.in_byte = 0;
                    self.set_transfered();
                }
            } else {
                // 写模式（Nestopia 写分支）：length != UNKNOWN 时把 $4024
                // 写锁存写入盘面；length >3 交付数据，==2 插入块间 gap，
                // ≤0 时若写入字节是块标记则按类型设定块长。
                if self.block_len != LEN_UNKNOWN {
                    if self.gap > 0 {
                        self.gap -= 1;
                    }
                    let data = self.out_byte;
                    if self.block_len > 3 {
                        self.block_len -= 1;
                        self.sides[self.current_side][self.data_pos] = data;
                        self.data_pos += 1;
                    } else if self.block_len == 2 {
                        // 块尾：无操作。
                    } else if self.block_len == 1 {
                        self.gap = GAP_NEXT;
                    } else {
                        self.block_len = 0;
                        if data.wrapping_sub(1) <= 3 {
                            // 标记字节写入当前位置，dataPos 推进到标记之后
                            //（Nestopia：++dataPos; *stream = data）。
                            self.sides[self.current_side][self.data_pos] = data;
                            self.data_pos += 1;
                            match data {
                                0x01 => self.block_len = LENGTH_INFO_BLOCK + 3,
                                0x02 => self.block_len = LENGTH_COUNT + 3,
                                0x03 => self.block_len = LENGTH_FILE_HEADER + 3,
                                _ => self.block_len = LEN_UNKNOWN,
                            }
                        }
                    }
                }
            }
            return;
        }
        // 磁头在扫描位但越界：回卷等待（数据位置保留，扫描开始时复位）。
        if self.head_pos > 0 {
            self.drive_count = CLK_REWIND;
            self.head_pos = 0;
            self.unready = true;
            return;
        }
        // 旋转完成 → 从面首开始新扫描。
        if self.ctrl & 0x02 == 0 {
            self.drive_count = CLK_BYTE;
            self.head_pos = 1;
            self.data_pos = 0;
            self.block_len = 0;
            self.gap = GAP_INIT + GAP_NEXT;
            self.unready = false;
        }
        // 停止位（bit1）置位：保持空闲（count=0）。
    }

    /// 读模式、gap 结束后的单字节交付（块结构感知，含 CRC 槽位合成）。
    fn advance_read_byte(&mut self) {
        // Nestopia 精确语义：length == UNKNOWN 时裸流交付（CRC 模式下
        // dataPos 回退 2，直到回卷）；length-- > 2 交付数据；旧值 2 为
        // CRC 槽 1（下个字节是块标记则合成 0x91）；旧值 ≤1 为 CRC 槽 2
        //（是标记则合成 0x88 并插入块间 gap，否则转入未知长度裸流）。
        if self.block_len == LEN_UNKNOWN {
            self.in_byte = self.sides[self.current_side][self.data_pos];
            if self.ctrl & 0x10 != 0 {
                // CRC 校验模式：硬件重读 CRC 区域（数据位置回退）。
                self.data_pos = self.data_pos.wrapping_sub(2);
            } else {
                self.data_pos += 1;
            }
            self.set_transfered();
        } else if self.block_len > 2 {
            self.block_len -= 1;
            let s = &self.sides[self.current_side];
            self.in_byte = s[self.data_pos];
            self.data_pos += 1;
            self.set_transfered();
        } else if self.block_len == 2 {
            // CRC 槽 1：.fds 不存 CRC；此处若是下一块标记则硬件填 0x91。
            self.block_len = 1;
            let b = self.sides[self.current_side][self.data_pos];
            if b <= 4 {
                self.in_byte = 0x91;
            } else {
                self.in_byte = b;
                self.data_pos += 1;
            }
            self.set_transfered();
        } else {
            // CRC 槽 2：下一字节为标记则填 0x88 并插入块间 gap。
            let b = self.sides[self.current_side][self.data_pos];
            if b <= 4 {
                self.in_byte = 0x88;
                self.block_len = 0;
                self.gap = GAP_NEXT;
            } else {
                self.in_byte = b;
                self.block_len = LEN_UNKNOWN;
                self.data_pos += 1;
            }
            self.set_transfered();
        }
        #[cfg(feature = "fds_trace")]
        if self.data_pos < 20 || self.data_pos % 10000 == 0 {
            eprintln!(
                "FDS byte {} = {:02X} blk {} gap {} ctrl {:02X}",
                self.data_pos.wrapping_sub(1),
                self.in_byte,
                self.block_len,
                self.gap,
                self.ctrl
            );
        }
    }

    /// 换面。
    pub fn eject_and_insert(&mut self, side: usize) {
        if self.sides.is_empty() {
            return;
        }
        self.current_side = side % self.sides.len();
        self.data_pos = 0;
        self.drive_count = 0;
        self.head_pos = 0;
        self.block_len = 0;
        self.gap = 0;
        self.unready = true;
        self.in_byte = 0x00;
        self.byte_flag = false;
    }
}

/// FDS 卡带：BIOS ROM + 32KB 工作 RAM + 8KB CHR RAM + 磁碟 + 音频。
#[derive(Debug)]
pub struct FdsCart {
    /// FDS BIOS（$E000-$FFFF 固定 8KB）。
    bios: Vec<u8>,
    /// 游戏工作 RAM（$6000-$DFFF，可写）。
    prg_ram: Vec<u8>,
    /// CHR RAM（8KB）。
    chr_ram: Vec<u8>,
    audio: FdsAudio,
    disk: FdsDisk,
    /// 最近一次音频输出（供 APU 混合）。
    last_audio_out: f32,
    /// 调试：$4032 读计数（定位 BIOS 轮询循环用）。
    pub dbg_4032_reads: u32,
    /// 调试：最近一次 $4032 读到的值。
    pub dbg_4032_value: u8,
    /// 调试：irq_line() 返回 true 的次数。
    pub dbg_irq_true: u32,
    /// 调试：磁盘内部状态快照。
    pub dbg_state: (bool, u8, bool),
}

impl FdsCart {
    /// 从原始 .fds 数据（多面按 65500 字节切分）与 8KB BIOS 构造。
    pub fn new(fds_data: &[u8], bios: &[u8]) -> Result<Self, ParseError> {
        if bios.len() != 8192 {
            return Err(ParseError(format!(
                "FDS BIOS 应为 8192 字节，实际 {}",
                bios.len()
            )));
        }
        if fds_data.is_empty() {
            return Err(ParseError("FDS 磁碟数据为空".into()));
        }
        Ok(Self {
            bios: bios.to_vec(),
            prg_ram: vec![0; 32 * 1024],
            chr_ram: vec![0; 8 * 1024],
            audio: FdsAudio::new(),
            disk: FdsDisk::new(split_sides(fds_data)),
            last_audio_out: 0.0,
            dbg_4032_reads: 0,
            dbg_4032_value: 0,
            dbg_irq_true: 0,
            dbg_state: (false, 0, false),
        })
    }

    /// 每步驱动：磁碟 + 音频时钟，返回最新音频输出。
    pub fn clock_cpu(&mut self, cycles: u32) -> f32 {
        self.disk.clock_cpu(cycles);
        for _ in 0..cycles {
            self.last_audio_out = self.audio.clock_cycle();
        }
        self.last_audio_out
    }

    pub fn disk(&mut self) -> &mut FdsDisk {
        &mut self.disk
    }

    /// IRQ 电平（磁碟计时器 IRQ ∨ FDS 音频不产生 IRQ）。
    pub fn irq_line(&mut self) -> bool {
        let v = self.disk.irq_line();
        self.dbg_state = (self.disk.byte_flag, self.disk.ctrl, self.disk.timer_pending);
        if v {
            self.dbg_irq_true += 1;
        }
        v
    }
}

/// 把原始 .fds 数据按 65500 字节切面（不足一面时补齐）。
/// 注意：raw 轨道转储不做任何头剥离——开头的 `01 "*NINTENDO-HVC*" 01`
/// 是磁盘信息块本身的数据（Nestopia FDS_RAW_ID 同样整体按面切分）。
fn split_sides(data: &[u8]) -> Vec<Vec<u8>> {
    let mut sides = Vec::new();
    let mut off = 0;
    while off + SIDE_SIZE <= data.len() {
        sides.push(data[off..off + SIDE_SIZE].to_vec());
        off += SIDE_SIZE;
    }
    if off < data.len() {
        let mut s = data[off..].to_vec();
        s.resize(SIDE_SIZE, 0xFF);
        sides.push(s);
    }
    sides
}

impl Mapper for FdsCart {
    fn cpu_read(&mut self, addr: u16) -> u8 {
        match addr {
            0x4032 => {
                self.dbg_4032_reads += 1;
                let v = self.disk.read(addr);
                self.dbg_4032_value = v;
                v
            }
            0x4020..=0x4026 | 0x4030..=0x4033 => self.disk.read(addr),
            0x4040..=0x4093 => self.audio.read(addr),
            0x6000..=0xDFFF => self.prg_ram[(addr - 0x6000) as usize],
            0xE000..=0xFFFF => self.bios[(addr - 0xE000) as usize],
            _ => 0,
        }
    }

    fn cpu_write(&mut self, addr: u16, val: u8) {
        match addr {
            0x4020..=0x4026 => {
                if addr == 0x4023 {
                    self.disk.set_regs_enabled(val & 1 != 0);
                    self.audio.enabled = val & 2 != 0;
                } else {
                    self.disk.write(addr, val);
                }
            }
            0x4040..=0x4093 => self.audio.write(addr, val),
            0x6000..=0xDFFF => self.prg_ram[(addr - 0x6000) as usize] = val,
            _ => {}
        }
    }

    fn ppu_read(&mut self, addr: u16) -> u8 {
        self.chr_ram[(addr as usize) & 0x1FFF]
    }

    fn ppu_write(&mut self, addr: u16, val: u8) {
        self.chr_ram[(addr as usize) & 0x1FFF] = val;
    }

    fn mirroring(&self) -> Mirroring {
        Mirroring::Vertical
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fds_cart_requires_bios() {
        let data = vec![0u8; SIDE_SIZE];
        assert!(FdsCart::new(&data, &[0u8; 8192]).is_ok());
        assert!(FdsCart::new(&data, &[0u8; 4096]).is_err());
        assert!(FdsCart::new(&[], &[0u8; 8192]).is_err());
    }

    #[test]
    fn wave_table_write_gated_by_wren() {
        let mut a = FdsAudio::new();
        a.write(0x4041, 0x20);
        assert_eq!(a.wave_ram[1], 0); // 未开写使能，写入被忽略
        a.write(0x4089, 0x80); // wren
        a.write(0x4041, 0x20);
        assert_eq!(a.wave_ram[1], 0x20);
        // 6bit 掩码
        a.write(0x4042, 0xFF);
        assert_eq!(a.wave_ram[2], 0x3F);
    }

    #[test]
    fn wave_output_frequency_zero_silent_center() {
        let mut a = FdsAudio::new();
        a.enabled = true;
        // 全 32（中心）波表 → 输出恒 0。
        a.wave_ram = [32; 64];
        for _ in 0..100 {
            assert_eq!(a.clock_cycle(), 0.0);
        }
    }

    #[test]
    fn wave_output_nonzero_with_freq() {
        let mut a = FdsAudio::new();
        a.enabled = true;
        a.write(0x4089, 0x80); // wren + master vol 0
        for (i, slot) in a.wave_ram.iter_mut().enumerate() {
            *slot = if i < 32 { 63 } else { 0 };
        }
        a.write(0x4089, 0x03); // 关 wren，master vol 3
        a.write(0x4080, 0x20); // 音量 32
        a.write(0x4082, 0x40); // 频率 64
        a.write(0x4083, 0x00);
        let mut any = false;
        for _ in 0..2000 {
            if a.clock_cycle().abs() > 0.01 {
                any = true;
            }
        }
        assert!(any, "方波波表应产生非零输出");
    }

    #[test]
    fn mod_table_signed_decode() {
        let mut a = FdsAudio::new();
        a.write(0x4084, 0x80); // mod halt → 允许写表
        a.write(0x4085, 0);
        a.write(0x4088, 0x1F); // 31 → +31
        a.write(0x4088, 0x20); // 32 → -32（6bit 二补码）
        assert_eq!(a.mod_table[0], 31);
        assert_eq!(a.mod_table[1], -32);
    }

    #[test]
    fn disk_irq_timer_fires() {
        let mut d = FdsDisk::new(vec![vec![0u8; SIDE_SIZE]]);
        d.set_regs_enabled(true);
        d.write(0x4020, 0x10); // latch 16 → 周期 17 CPU 周期
        d.write(0x4022, 0x02); // 使能 IRQ（非重复）
        d.clock_cpu(20);
        assert_eq!(d.read(0x4030), 1);
        assert_eq!(d.read(0x4030), 0, "读后清除");
    }

    #[test]
    fn disk_data_reads_advance() {
        let mut side = vec![0u8; SIDE_SIZE];
        // 面首必须是块标记（0x01-0x04）才会启动块传输。
        side[0] = 0x01;
        side[1] = 0x22;
        side[2] = 0x33;
        let mut d = FdsDisk::new(vec![side]);
        d.set_regs_enabled(true);
        // 启动马达 + 扫描（bit0=1 马达开、bit1=0、bit2=1 读模式）。
        d.write(0x4025, 0x05);
        // 旋转 + 首圈 gap（GAP_INIT+GAP_NEXT）+ 1 个字节间隔后，标记字节就绪。
        d.clock_cpu(CLK_MOTOR + (GAP_INIT + GAP_NEXT + 1) * CLK_BYTE);
        assert_eq!(d.read(0x4031), 0x01);
        assert_eq!(d.read(0x4030) & 2, 0, "读后字节标志清除");
        d.clock_cpu(CLK_BYTE);
        assert_eq!(d.read(0x4031), 0x22);
        d.clock_cpu(CLK_BYTE);
        assert_eq!(d.read(0x4031), 0x33);
    }

    #[test]
    fn side_split() {
        let data = vec![0xAA; SIDE_SIZE + 100];
        let sides = split_sides(&data);
        assert_eq!(sides.len(), 2);
        assert_eq!(sides[1][0], 0xAA);
        assert_eq!(sides[1][SIDE_SIZE - 1], 0xFF, "余数面补齐 0xFF");
        let data = vec![0xAA; SIDE_SIZE * 2 + 5];
        let sides = split_sides(&data);
        assert_eq!(sides.len(), 3);
        // 整数面数：不产生余数面（含 FIM 头文本的 raw 轨道也不剥离）。
        let data = vec![0x01; SIDE_SIZE];
        let sides = split_sides(&data);
        assert_eq!(sides.len(), 1);
        assert_eq!(sides[0][0], 0x01);
    }
}
