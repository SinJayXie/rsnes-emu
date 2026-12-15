//! 6502 CPU 核心（2A03 行为）：官方 151 条指令 + 全部非法 opcode、
//! 13 种寻址模式、NMI/IRQ/BRK 中断、OAM DMA 周期注入。
//!
//! 要点：
//! - ADC/SBC 始终二进制运算（NES 的 D 标志无效，SED/CLD 仅影响标志位本身）。
//! - 中断不清除 D 标志（2A03 行为）。
//! - NMI 为边沿触发（[`Cpu::set_nmi`] 传入电平，上升沿挂起）；IRQ 为电平触发。
//! - 中断轮询发生在上一条指令最后周期之后、下一条指令执行之前。
//! - `step()` 返回类型为 u16：OAM DMA 一步可达 514+ 周期，u8 无法容纳。

use crate::bus::{CpuBus, CpuMem, NullPpu};

// 状态标志位（bit5 U 在 2A03 中恒读出为 1）。
const FC: u8 = 0x01; // 进位
const FZ: u8 = 0x02; // 零
const FI: u8 = 0x04; // 中断禁止
const FD: u8 = 0x08; // 十进制（NES 无效）
const FB: u8 = 0x10; // B 标志（仅存在于压栈值）
const FU: u8 = 0x20; // 未使用位（恒 1）
const FV: u8 = 0x40; // 溢出
const FN: u8 = 0x80; // 负

/// 6502 CPU。泛型 `B` 为总线（实现 [`CpuMem`]），默认 [`CpuBus`]（无 PPU）。
pub struct Cpu<B: CpuMem = CpuBus<NullPpu>> {
    pub a: u8,
    pub x: u8,
    pub y: u8,
    pub sp: u8,
    pub pc: u16,
    pub p: u8,
    /// CPU 总线（RAM / PPU 寄存器 / 手柄 / 卡带）。
    pub bus: B,
    /// NMI 输入线当前电平（用于边沿检测）。
    nmi_line: bool,
    /// NMI 已挂起（边沿触发后保持到被服务）。
    nmi_pending: bool,
    /// IRQ 输入线电平。
    irq_line: bool,
    /// JAM/KIL 后死循环空转。
    halted: bool,
    /// 累计 CPU 周期数（自上电/reset 起）。
    pub cycle_total: u64,
    /// 调试（pc_trace feature）：Some(log) 时记录每次 JSR（周期、PC、目标）。
    #[cfg(feature = "pc_trace")]
    pub jsr_log: Option<Vec<(u32, u16, u16)>>,
}

impl<B: CpuMem> Cpu<B> {
    /// 构造并复位（含 7 周期 reset 时序，读 $FFFC/$FFFD 向量）。
    pub fn new(bus: B) -> Self {
        let mut cpu = Cpu {
            a: 0,
            x: 0,
            y: 0,
            sp: 0,
            pc: 0,
            p: 0,
            bus,
            nmi_line: false,
            nmi_pending: false,
            irq_line: false,
            halted: false,
            cycle_total: 0,
            #[cfg(feature = "pc_trace")]
            jsr_log: None,
        };
        cpu.reset();
        cpu
    }

    /// 硬件 reset：SP 减 3（0→$FD）、置 I、清 D、读复位向量，7 周期。
    pub fn reset(&mut self) {
        self.sp = self.sp.wrapping_sub(3);
        self.p = (self.p & !FD) | FI | FU;
        self.pc = self.read16(0xFFFC);
        self.halted = false;
        self.nmi_pending = false;
        self.cycle_total += 7;
    }

    /// NMI 输入线：电平上升沿挂起一次 NMI（不受 I 标志影响）。
    pub fn set_nmi(&mut self, level: bool) {
        if level && !self.nmi_line {
            self.nmi_pending = true;
        }
        self.nmi_line = level;
    }

    /// IRQ 输入线电平（受 I 标志屏蔽）。
    pub fn set_irq(&mut self, level: bool) {
        self.irq_line = level;
    }

    /// 是否处于 JAM 死循环。
    pub fn halted(&self) -> bool {
        self.halted
    }

    /// 序列化 CPU 本体状态（寄存器 + 中断线 + 累计周期）。
    /// 总线状态由 [`CpuBus`](crate::bus::CpuBus) 的 save_state 单独负责。
    pub fn save_state(&mut self, w: &mut crate::savestate::StateWriter) {
        w.write_u8(self.a);
        w.write_u8(self.x);
        w.write_u8(self.y);
        w.write_u8(self.sp);
        w.write_u16(self.pc);
        w.write_u8(self.p);
        w.write_bool(self.nmi_line);
        w.write_bool(self.nmi_pending);
        w.write_bool(self.irq_line);
        w.write_bool(self.halted);
        w.write_u64(self.cycle_total);
    }

    /// 从存档恢复 CPU 本体状态。失败时不修改任何字段。
    pub fn load_state(&mut self, r: &mut crate::savestate::StateReader) -> Result<(), crate::savestate::StateError> {
        let a = r.read_u8()?;
        let x = r.read_u8()?;
        let y = r.read_u8()?;
        let sp = r.read_u8()?;
        let pc = r.read_u16()?;
        let p = r.read_u8()?;
        let nmi_line = r.read_bool()?;
        let nmi_pending = r.read_bool()?;
        let irq_line = r.read_bool()?;
        let halted = r.read_bool()?;
        let cycle_total = r.read_u64()?;
        self.a = a;
        self.x = x;
        self.y = y;
        self.sp = sp;
        self.pc = pc;
        self.p = p;
        self.nmi_line = nmi_line;
        self.nmi_pending = nmi_pending;
        self.irq_line = irq_line;
        self.halted = halted;
        self.cycle_total = cycle_total;
        Ok(())
    }

    /// 执行一步：先消费挂起的 OAM DMA（513/514 周期），再轮询中断，
    /// 最后执行一条指令；返回本步消耗的 CPU 周期数。
    pub fn step(&mut self) -> u16 {
        if self.halted {
            // JAM/KIL：死循环空转。
            self.cycle_total += 2;
            return 2;
        }
        let mut cycles: u64 = 0;

        // OAM DMA：写 $4014 后由 CPU 层消费。若上一条指令结束于奇周期，
        // 补 1 个对齐周期（513/514）。
        if let Some(page) = self.bus.take_pending_dma() {
            cycles += 513 + (self.cycle_total & 1);
            for i in 0..256u16 {
                let v = self.bus.read((page as u16) << 8 | i);
                self.bus.write_oam_dma_byte(v);
            }
        }

        // 中断轮询（NMI 优先于 IRQ），7 周期序列。
        if self.nmi_pending {
            self.nmi_pending = false;
            cycles += 7;
            self.cycle_total += cycles;
            let _ = self.do_interrupt(0xFFFA, false);
            return cycles as u16;
        }
        if self.irq_line && self.p & FI == 0 {
            cycles += 7;
            self.cycle_total += cycles;
            let _ = self.do_interrupt(0xFFFE, false);
            return cycles as u16;
        }

        cycles += self.exec() as u64;
        self.cycle_total += cycles;
        cycles as u16
    }

    // ---------- 内存访问 ----------

    fn read16(&mut self, addr: u16) -> u16 {
        let lo = self.bus.read(addr) as u16;
        let hi = self.bus.read(addr.wrapping_add(1)) as u16;
        (hi << 8) | lo
    }

    /// 取操作码/操作数字节并前移 PC。
    fn fetch8(&mut self) -> u8 {
        let v = self.bus.read(self.pc);
        self.pc = self.pc.wrapping_add(1);
        v
    }

    fn fetch16(&mut self) -> u16 {
        let lo = self.fetch8() as u16;
        let hi = self.fetch8() as u16;
        (hi << 8) | lo
    }

    fn push(&mut self, v: u8) {
        self.bus.write(0x0100 | self.sp as u16, v);
        self.sp = self.sp.wrapping_sub(1);
    }

    fn pull(&mut self) -> u8 {
        self.sp = self.sp.wrapping_add(1);
        self.bus.read(0x0100 | self.sp as u16)
    }

    // ---------- 寻址模式（返回 目标地址, 页跨界附加周期） ----------

    /// 立即数：返回操作数字节所在地址并前移 PC。
    fn am_imm(&mut self) -> (u16, u8) {
        let a = self.pc;
        self.pc = self.pc.wrapping_add(1);
        (a, 0)
    }

    fn am_zp(&mut self) -> (u16, u8) {
        (self.fetch8() as u16, 0)
    }

    fn am_zpx(&mut self) -> (u16, u8) {
        let b = self.fetch8() as u16;
        ((b + self.x as u16) & 0xFF, 0)
    }

    fn am_zpy(&mut self) -> (u16, u8) {
        let b = self.fetch8() as u16;
        ((b + self.y as u16) & 0xFF, 0)
    }

    fn am_abs(&mut self) -> (u16, u8) {
        (self.fetch16(), 0)
    }

    fn am_absx(&mut self) -> (u16, u8) {
        let b = self.fetch16();
        let a = b.wrapping_add(self.x as u16);
        (a, u8::from(a & 0xFF00 != b & 0xFF00))
    }

    fn am_absy(&mut self) -> (u16, u8) {
        let b = self.fetch16();
        let a = b.wrapping_add(self.y as u16);
        (a, u8::from(a & 0xFF00 != b & 0xFF00))
    }

    /// 间接（仅 JMP）：低字节处页内回卷 bug。
    fn am_ind(&mut self) -> (u16, u8) {
        let ptr = self.fetch16();
        let lo = self.bus.read(ptr) as u16;
        let hi = self.bus.read((ptr & 0xFF00) | ((ptr + 1) & 0x00FF)) as u16;
        ((hi << 8) | lo, 0)
    }

    /// (零页,X)：先加 X（页内回卷）再取指针。
    fn am_izx(&mut self) -> (u16, u8) {
        let z = (self.fetch8() as u16 + self.x as u16) & 0xFF;
        let lo = self.bus.read(z) as u16;
        let hi = self.bus.read((z + 1) & 0xFF) as u16;
        ((hi << 8) | lo, 0)
    }

    /// (零页),Y：先取指针再加 Y，读操作页跨界 +1 周期。
    fn am_izy(&mut self) -> (u16, u8) {
        let z = self.fetch8() as u16;
        let lo = self.bus.read(z) as u16;
        let hi = self.bus.read((z + 1) & 0xFF) as u16;
        let b = (hi << 8) | lo;
        let a = b.wrapping_add(self.y as u16);
        (a, u8::from(a & 0xFF00 != b & 0xFF00))
    }

    /// 相对寻址（分支）：PC 已指向下一条指令，目标可能跨界。
    fn am_rel(&mut self) -> (u16, u8) {
        let off = self.fetch8() as i8 as i16;
        let target = self.pc.wrapping_add(off as u16);
        let cross = u8::from(target & 0xFF00 != self.pc & 0xFF00);
        (target, cross)
    }

    // ---------- 标志与运算辅助 ----------

    fn set_zn(&mut self, v: u8) {
        self.p = (self.p & !(FZ | FN)) | if v == 0 { FZ } else { 0 } | (v & FN);
    }

    /// ADC：始终二进制（D 标志无效）。
    fn adc(&mut self, v: u8) {
        let c = u16::from(self.p & FC != 0);
        let sum = self.a as u16 + v as u16 + c;
        let overflow = (!(self.a ^ v) & (self.a ^ sum as u8)) & 0x80 != 0;
        self.p = (self.p & !(FC | FV))
            | u8::from(sum > 0xFF) * FC
            | u8::from(overflow) * FV;
        self.a = sum as u8;
        self.set_zn(self.a);
    }

    /// SBC = ADC(~v)。
    fn sbc(&mut self, v: u8) {
        self.adc(!v);
    }

    fn and(&mut self, v: u8) {
        self.a &= v;
        self.set_zn(self.a);
    }

    fn ora(&mut self, v: u8) {
        self.a |= v;
        self.set_zn(self.a);
    }

    fn eor(&mut self, v: u8) {
        self.a ^= v;
        self.set_zn(self.a);
    }

    fn cmp_reg(&mut self, reg: u8, v: u8) {
        let r = reg.wrapping_sub(v);
        self.p = (self.p & !FC) | u8::from(reg >= v) * FC;
        self.set_zn(r);
    }

    fn cmp_a(&mut self, v: u8) {
        self.cmp_reg(self.a, v);
    }

    fn cmp_x(&mut self, v: u8) {
        self.cmp_reg(self.x, v);
    }

    fn cmp_y(&mut self, v: u8) {
        self.cmp_reg(self.y, v);
    }

    fn bit(&mut self, v: u8) {
        self.p = (self.p & !(FZ | FV | FN))
            | u8::from(self.a & v == 0) * FZ
            | (v & (FV | FN));
    }

    // ---- 移位 / RMW 值运算（返回写入内存的新值） ----

    fn asl_val(&mut self, v: u8) -> u8 {
        self.p = (self.p & !FC) | (v >> 7);
        let r = v << 1;
        self.set_zn(r);
        r
    }

    fn lsr_val(&mut self, v: u8) -> u8 {
        self.p = (self.p & !FC) | (v & 1);
        let r = v >> 1;
        self.set_zn(r);
        r
    }

    fn rol_val(&mut self, v: u8) -> u8 {
        let c = v >> 7;
        let r = (v << 1) | (self.p & FC);
        self.p = (self.p & !FC) | c;
        self.set_zn(r);
        r
    }

    fn ror_val(&mut self, v: u8) -> u8 {
        let c = v & 1;
        let r = (v >> 1) | ((self.p & FC) << 7);
        self.p = (self.p & !FC) | c;
        self.set_zn(r);
        r
    }

    fn inc_val(&mut self, v: u8) -> u8 {
        let r = v.wrapping_add(1);
        self.set_zn(r);
        r
    }

    fn dec_val(&mut self, v: u8) -> u8 {
        let r = v.wrapping_sub(1);
        self.set_zn(r);
        r
    }

    // ---- 非法 RMW 组合指令 ----

    fn slo(&mut self, v: u8) -> u8 {
        let r = self.asl_val(v);
        self.a |= r;
        r
    }

    fn rla(&mut self, v: u8) -> u8 {
        let r = self.rol_val(v);
        self.a &= r;
        r
    }

    fn sre(&mut self, v: u8) -> u8 {
        let r = self.lsr_val(v);
        self.a ^= r;
        r
    }

    fn rra(&mut self, v: u8) -> u8 {
        let r = self.ror_val(v);
        self.adc(r);
        r
    }

    fn dcp(&mut self, v: u8) -> u8 {
        let r = self.dec_val(v);
        self.cmp_reg(self.a, r);
        r
    }

    fn isb(&mut self, v: u8) -> u8 {
        let r = self.inc_val(v);
        self.sbc(r);
        r
    }

    // ---- 装载 / 存储目标 ----

    fn ld_a(&mut self, v: u8) {
        self.a = v;
        self.set_zn(v);
    }

    fn ld_x(&mut self, v: u8) {
        self.x = v;
        self.set_zn(v);
    }

    fn ld_y(&mut self, v: u8) {
        self.y = v;
        self.set_zn(v);
    }

    fn ld_lax(&mut self, v: u8) {
        self.a = v;
        self.x = v;
        self.set_zn(v);
    }

    // ---------- 通用执行模板 ----------

    /// 读操作数并运算（含页跨界附加周期）。
    fn op_val(&mut self, am: fn(&mut Self) -> (u16, u8), base: u8, f: fn(&mut Self, u8)) -> u8 {
        let (a, c) = am(self);
        let v = self.bus.read(a);
        f(self, v);
        base + c
    }

    /// 装载寄存器（含页跨界附加周期）。
    fn load(&mut self, am: fn(&mut Self) -> (u16, u8), base: u8, f: fn(&mut Self, u8)) -> u8 {
        let (a, c) = am(self);
        let v = self.bus.read(a);
        f(self, v);
        base + c
    }

    /// 存储指令：写不产生页跨界附加周期。
    fn store(&mut self, m: (u16, u8), base: u8, val: u8) -> u8 {
        let (a, _) = m;
        self.bus.write(a, val);
        base
    }

    /// 零页 RMW（读-改-写）。
    fn rmw_zp(&mut self, f: fn(&mut Self, u8) -> u8) -> u8 {
        let (a, _) = self.am_zp();
        let v = self.bus.read(a);
        let r = f(self, v);
        self.bus.write(a, r);
        5
    }

    fn rmw_zpx(&mut self, f: fn(&mut Self, u8) -> u8) -> u8 {
        let (a, _) = self.am_zpx();
        let v = self.bus.read(a);
        let r = f(self, v);
        self.bus.write(a, r);
        6
    }

    fn rmw_abs(&mut self, f: fn(&mut Self, u8) -> u8) -> u8 {
        let (a, _) = self.am_abs();
        let v = self.bus.read(a);
        let r = f(self, v);
        self.bus.write(a, r);
        6
    }

    /// RMW abs,X：基础 7 周期，页跨界 +1（2A03 实测行为）。
    fn rmw_absx(&mut self, f: fn(&mut Self, u8) -> u8) -> u8 {
        let (a, c) = self.am_absx();
        let v = self.bus.read(a);
        let r = f(self, v);
        self.bus.write(a, r);
        7 + c
    }

    fn rmw_izx(&mut self, f: fn(&mut Self, u8) -> u8) -> u8 {
        let (a, _) = self.am_izx();
        let v = self.bus.read(a);
        let r = f(self, v);
        self.bus.write(a, r);
        6
    }

    /// RMW (zp),Y：基础 8 周期，页跨界 +1。
    fn rmw_izy(&mut self, f: fn(&mut Self, u8) -> u8) -> u8 {
        let (a, c) = self.am_izy();
        let v = self.bus.read(a);
        let r = f(self, v);
        self.bus.write(a, r);
        8 + c
    }

    /// RMW abs,Y：基础 7 周期，页跨界 +1。
    fn rmw_absy(&mut self, f: fn(&mut Self, u8) -> u8) -> u8 {
        let (a, c) = self.am_absy();
        let v = self.bus.read(a);
        let r = f(self, v);
        self.bus.write(a, r);
        7 + c
    }

    /// 分支：未取 2 周期；取 3；取且跨界 4。
    fn branch(&mut self, cond: bool) -> u8 {
        let (target, cross) = self.am_rel();
        if cond {
            self.pc = target;
            3 + cross
        } else {
            2
        }
    }

    /// 中断/BRK 序列：7 周期，推 PC、推 P（BRK 置 B），置 I，不清 D。
    fn do_interrupt(&mut self, vector: u16, brk: bool) -> u8 {
        let pc = self.pc;
        self.push((pc >> 8) as u8);
        self.push(pc as u8);
        let flags = if brk { self.p | FB | FU } else { (self.p & !FB) | FU };
        self.push(flags);
        self.p |= FI;
        self.pc = self.read16(vector);
        7
    }

    /// 取操作码并执行，返回指令周期数。
    fn exec(&mut self) -> u8 {
        let op = self.fetch8();
        match op {
            // ---------- LDA ----------
            0xA9 => self.load(Self::am_imm, 2, Self::ld_a),
            0xA5 => self.load(Self::am_zp, 3, Self::ld_a),
            0xB5 => self.load(Self::am_zpx, 4, Self::ld_a),
            0xAD => self.load(Self::am_abs, 4, Self::ld_a),
            0xBD => self.load(Self::am_absx, 4, Self::ld_a),
            0xB9 => self.load(Self::am_absy, 4, Self::ld_a),
            0xA1 => self.load(Self::am_izx, 6, Self::ld_a),
            0xB1 => self.load(Self::am_izy, 5, Self::ld_a),
            // ---------- LDX / LDY ----------
            0xA2 => self.load(Self::am_imm, 2, Self::ld_x),
            0xA6 => self.load(Self::am_zp, 3, Self::ld_x),
            0xB6 => self.load(Self::am_zpy, 4, Self::ld_x),
            0xAE => self.load(Self::am_abs, 4, Self::ld_x),
            0xBE => self.load(Self::am_absy, 4, Self::ld_x),
            0xA0 => self.load(Self::am_imm, 2, Self::ld_y),
            0xA4 => self.load(Self::am_zp, 3, Self::ld_y),
            0xB4 => self.load(Self::am_zpx, 4, Self::ld_y),
            0xAC => self.load(Self::am_abs, 4, Self::ld_y),
            0xBC => self.load(Self::am_absx, 4, Self::ld_y),
            // ---------- STA / STX / STY ----------
            0x85 => { let (a, _) = self.am_zp(); self.store((a, 0), 3, self.a) }
            0x95 => { let (a, _) = self.am_zpx(); self.store((a, 0), 4, self.a) }
            0x8D => { let (a, _) = self.am_abs(); self.store((a, 0), 4, self.a) }
            0x9D => { let (a, _) = self.am_absx(); self.store((a, 0), 5, self.a) }
            0x99 => { let (a, _) = self.am_absy(); self.store((a, 0), 5, self.a) }
            0x81 => { let (a, _) = self.am_izx(); self.store((a, 0), 6, self.a) }
            0x91 => { let (a, _) = self.am_izy(); self.store((a, 0), 6, self.a) }
            0x86 => { let (a, _) = self.am_zp(); self.store((a, 0), 3, self.x) }
            0x96 => { let (a, _) = self.am_zpy(); self.store((a, 0), 4, self.x) }
            0x8E => { let (a, _) = self.am_abs(); self.store((a, 0), 4, self.x) }
            0x84 => { let (a, _) = self.am_zp(); self.store((a, 0), 3, self.y) }
            0x94 => { let (a, _) = self.am_zpx(); self.store((a, 0), 4, self.y) }
            0x8C => { let (a, _) = self.am_abs(); self.store((a, 0), 4, self.y) }
            // ---------- 数据传送 ----------
            0xAA => { self.ld_x(self.a); 2 } // TAX
            0xA8 => { self.ld_y(self.a); 2 } // TAY
            0x8A => { self.ld_a(self.x); 2 } // TXA
            0x98 => { self.ld_a(self.y); 2 } // TYA
            0xBA => { self.ld_x(self.sp); 2 } // TSX（置 Z/N）
            0x9A => { self.sp = self.x; 2 } // TXS（不影响标志）
            // ---------- 栈 ----------
            0x48 => { self.push(self.a); 3 } // PHA
            0x08 => { self.push(self.p | FB | FU); 3 } // PHP
            0x68 => { let v = self.pull(); self.ld_a(v); 4 } // PLA
            0x28 => { self.p = (self.pull() & !FB) | FU; 4 } // PLP
            // ---------- 逻辑 ----------
            0x29 => self.op_val(Self::am_imm, 2, Self::and),
            0x25 => self.op_val(Self::am_zp, 3, Self::and),
            0x35 => self.op_val(Self::am_zpx, 4, Self::and),
            0x2D => self.op_val(Self::am_abs, 4, Self::and),
            0x3D => self.op_val(Self::am_absx, 4, Self::and),
            0x39 => self.op_val(Self::am_absy, 4, Self::and),
            0x21 => self.op_val(Self::am_izx, 6, Self::and),
            0x31 => self.op_val(Self::am_izy, 5, Self::and),
            0x09 => self.op_val(Self::am_imm, 2, Self::ora),
            0x05 => self.op_val(Self::am_zp, 3, Self::ora),
            0x15 => self.op_val(Self::am_zpx, 4, Self::ora),
            0x0D => self.op_val(Self::am_abs, 4, Self::ora),
            0x1D => self.op_val(Self::am_absx, 4, Self::ora),
            0x19 => self.op_val(Self::am_absy, 4, Self::ora),
            0x01 => self.op_val(Self::am_izx, 6, Self::ora),
            0x11 => self.op_val(Self::am_izy, 5, Self::ora),
            0x49 => self.op_val(Self::am_imm, 2, Self::eor),
            0x45 => self.op_val(Self::am_zp, 3, Self::eor),
            0x55 => self.op_val(Self::am_zpx, 4, Self::eor),
            0x4D => self.op_val(Self::am_abs, 4, Self::eor),
            0x5D => self.op_val(Self::am_absx, 4, Self::eor),
            0x59 => self.op_val(Self::am_absy, 4, Self::eor),
            0x41 => self.op_val(Self::am_izx, 6, Self::eor),
            0x51 => self.op_val(Self::am_izy, 5, Self::eor),
            // ---------- 算术 ----------
            0x69 => self.op_val(Self::am_imm, 2, Self::adc),
            0x65 => self.op_val(Self::am_zp, 3, Self::adc),
            0x75 => self.op_val(Self::am_zpx, 4, Self::adc),
            0x6D => self.op_val(Self::am_abs, 4, Self::adc),
            0x7D => self.op_val(Self::am_absx, 4, Self::adc),
            0x79 => self.op_val(Self::am_absy, 4, Self::adc),
            0x61 => self.op_val(Self::am_izx, 6, Self::adc),
            0x71 => self.op_val(Self::am_izy, 5, Self::adc),
            0xE9 => self.op_val(Self::am_imm, 2, Self::sbc),
            0xE5 => self.op_val(Self::am_zp, 3, Self::sbc),
            0xF5 => self.op_val(Self::am_zpx, 4, Self::sbc),
            0xED => self.op_val(Self::am_abs, 4, Self::sbc),
            0xFD => self.op_val(Self::am_absx, 4, Self::sbc),
            0xF9 => self.op_val(Self::am_absy, 4, Self::sbc),
            0xE1 => self.op_val(Self::am_izx, 6, Self::sbc),
            0xF1 => self.op_val(Self::am_izy, 5, Self::sbc),
            // ---------- 比较 ----------
            0xC9 => self.op_val(Self::am_imm, 2, Self::cmp_a),
            0xC5 => self.op_val(Self::am_zp, 3, Self::cmp_a),
            0xD5 => self.op_val(Self::am_zpx, 4, Self::cmp_a),
            0xCD => self.op_val(Self::am_abs, 4, Self::cmp_a),
            0xDD => self.op_val(Self::am_absx, 4, Self::cmp_a),
            0xD9 => self.op_val(Self::am_absy, 4, Self::cmp_a),
            0xC1 => self.op_val(Self::am_izx, 6, Self::cmp_a),
            0xD1 => self.op_val(Self::am_izy, 5, Self::cmp_a),
            0xE0 => self.op_val(Self::am_imm, 2, Self::cmp_x),
            0xE4 => self.op_val(Self::am_zp, 3, Self::cmp_x),
            0xEC => self.op_val(Self::am_abs, 4, Self::cmp_x),
            0xC0 => self.op_val(Self::am_imm, 2, Self::cmp_y),
            0xC4 => self.op_val(Self::am_zp, 3, Self::cmp_y),
            0xCC => self.op_val(Self::am_abs, 4, Self::cmp_y),
            0x24 => self.op_val(Self::am_zp, 3, Self::bit),
            0x2C => self.op_val(Self::am_abs, 4, Self::bit),
            // ---------- 位测试 ----------
            // ---------- 移位（累加器） ----------
            0x0A => { self.a = self.asl_val(self.a); 2 }
            0x4A => { self.a = self.lsr_val(self.a); 2 }
            0x2A => { self.a = self.rol_val(self.a); 2 }
            0x6A => { self.a = self.ror_val(self.a); 2 }
            // ---------- 移位（内存 RMW） ----------
            0x06 => self.rmw_zp(Self::asl_val),
            0x16 => self.rmw_zpx(Self::asl_val),
            0x0E => self.rmw_abs(Self::asl_val),
            0x1E => self.rmw_absx(Self::asl_val),
            0x46 => self.rmw_zp(Self::lsr_val),
            0x56 => self.rmw_zpx(Self::lsr_val),
            0x4E => self.rmw_abs(Self::lsr_val),
            0x5E => self.rmw_absx(Self::lsr_val),
            0x26 => self.rmw_zp(Self::rol_val),
            0x36 => self.rmw_zpx(Self::rol_val),
            0x2E => self.rmw_abs(Self::rol_val),
            0x3E => self.rmw_absx(Self::rol_val),
            0x66 => self.rmw_zp(Self::ror_val),
            0x76 => self.rmw_zpx(Self::ror_val),
            0x6E => self.rmw_abs(Self::ror_val),
            0x7E => self.rmw_absx(Self::ror_val),
            // ---------- 加减 1 ----------
            0xE6 => self.rmw_zp(Self::inc_val),
            0xF6 => self.rmw_zpx(Self::inc_val),
            0xEE => self.rmw_abs(Self::inc_val),
            0xFE => self.rmw_absx(Self::inc_val),
            0xC6 => self.rmw_zp(Self::dec_val),
            0xD6 => self.rmw_zpx(Self::dec_val),
            0xCE => self.rmw_abs(Self::dec_val),
            0xDE => self.rmw_absx(Self::dec_val),
            0xE8 => { self.ld_x(self.x.wrapping_add(1)); 2 } // INX
            0xC8 => { self.ld_y(self.y.wrapping_add(1)); 2 } // INY
            0xCA => { self.ld_x(self.x.wrapping_sub(1)); 2 } // DEX
            0x88 => { self.ld_y(self.y.wrapping_sub(1)); 2 } // DEY
            // ---------- 标志 ----------
            0x18 => { self.p &= !FC; 2 } // CLC
            0x38 => { self.p |= FC; 2 } // SEC
            0x58 => { self.p &= !FI; 2 } // CLI
            0x78 => { self.p |= FI; 2 } // SEI
            0xB8 => { self.p &= !FV; 2 } // CLV
            0xD8 => { self.p &= !FD; 2 } // CLD
            0xF8 => { self.p |= FD; 2 } // SED
            // ---------- 跳转 / 子程序 ----------
            0x4C => { self.pc = self.fetch16(); 3 } // JMP abs
            0x6C => { let (a, _) = self.am_ind(); self.pc = a; 5 } // JMP (ind)，含页内回卷 bug
            0x20 => {
                // JSR：推入返回地址-1（指向操作数高字节）。
                let lo = self.fetch8() as u16;
                let ret = self.pc;
                #[cfg(feature = "pc_trace")]
                if let Some(log) = self.jsr_log.as_mut() {
                    let hi = u16::from(self.bus.read(ret));
                    log.push((self.cycle_total as u32, ret - 1, (hi << 8) | lo));
                }
                self.push((ret >> 8) as u8);
                self.push(ret as u8);
                let hi = self.fetch8() as u16;
                self.pc = (hi << 8) | lo;
                6
            }
            0x60 => {
                // RTS：弹出地址 +1。
                let lo = self.pull() as u16;
                let hi = self.pull() as u16;
                self.pc = ((hi << 8) | lo).wrapping_add(1);
                6
            }
            0x40 => {
                // RTI：先弹 P 再弹 PC。
                self.p = (self.pull() & !FB) | FU;
                let lo = self.pull() as u16;
                let hi = self.pull() as u16;
                self.pc = (hi << 8) | lo;
                6
            }
            0x00 => {
                // BRK：读签名字节后 PC=操作码+2 入栈，推 P 时置 B，向量 $FFFE。
                let _sig = self.bus.read(self.pc);
                self.pc = self.pc.wrapping_add(1);
                self.do_interrupt(0xFFFE, true)
            }
            // ---------- 分支 ----------
            0x10 => self.branch(self.p & FN == 0), // BPL
            0x30 => self.branch(self.p & FN != 0), // BMI
            0x50 => self.branch(self.p & FV == 0), // BVC
            0x70 => self.branch(self.p & FV != 0), // BVS
            0x90 => self.branch(self.p & FC == 0), // BCC
            0xB0 => self.branch(self.p & FC != 0), // BCS
            0xD0 => self.branch(self.p & FZ == 0), // BNE
            0xF0 => self.branch(self.p & FZ != 0), // BEQ
            // ---------- LAX（A 与 X 同时装载） ----------
            0xA7 => self.load(Self::am_zp, 3, Self::ld_lax),
            0xB7 => self.load(Self::am_zpy, 4, Self::ld_lax),
            0xAF => self.load(Self::am_abs, 4, Self::ld_lax),
            0xBF => self.load(Self::am_absy, 4, Self::ld_lax),
            0xA3 => self.load(Self::am_izx, 6, Self::ld_lax),
            0xB3 => self.load(Self::am_izy, 5, Self::ld_lax),
            0xAB => self.load(Self::am_imm, 2, Self::ld_lax), // LAX imm（不稳定，按直接装载实现）
            // ---------- SAX（存 A&X） ----------
            0x87 => { let (a, _) = self.am_zp(); self.store((a, 0), 3, self.a & self.x) }
            0x97 => { let (a, _) = self.am_zpy(); self.store((a, 0), 4, self.a & self.x) }
            0x8F => { let (a, _) = self.am_abs(); self.store((a, 0), 4, self.a & self.x) }
            0x83 => { let (a, _) = self.am_izx(); self.store((a, 0), 6, self.a & self.x) }
            // ---------- DCP / ISB ----------
            0xC7 => self.rmw_zp(Self::dcp),
            0xD7 => self.rmw_zpx(Self::dcp),
            0xCF => self.rmw_abs(Self::dcp),
            0xDF => self.rmw_absx(Self::dcp),
            0xDB => self.rmw_absy(Self::dcp),
            0xC3 => self.rmw_izx(Self::dcp),
            0xD3 => self.rmw_izy(Self::dcp),
            0xE7 => self.rmw_zp(Self::isb),
            0xF7 => self.rmw_zpx(Self::isb),
            0xEF => self.rmw_abs(Self::isb),
            0xFF => self.rmw_absx(Self::isb),
            0xFB => self.rmw_absy(Self::isb),
            0xE3 => self.rmw_izx(Self::isb),
            0xF3 => self.rmw_izy(Self::isb),
            // ---------- SLO / RLA / SRE / RRA ----------
            0x07 => self.rmw_zp(Self::slo),
            0x17 => self.rmw_zpx(Self::slo),
            0x0F => self.rmw_abs(Self::slo),
            0x1F => self.rmw_absx(Self::slo),
            0x1B => self.rmw_absy(Self::slo),
            0x03 => self.rmw_izx(Self::slo),
            0x13 => self.rmw_izy(Self::slo),
            0x27 => self.rmw_zp(Self::rla),
            0x37 => self.rmw_zpx(Self::rla),
            0x2F => self.rmw_abs(Self::rla),
            0x3F => self.rmw_absx(Self::rla),
            0x3B => self.rmw_absy(Self::rla),
            0x23 => self.rmw_izx(Self::rla),
            0x33 => self.rmw_izy(Self::rla),
            0x47 => self.rmw_zp(Self::sre),
            0x57 => self.rmw_zpx(Self::sre),
            0x4F => self.rmw_abs(Self::sre),
            0x5F => self.rmw_absx(Self::sre),
            0x5B => self.rmw_absy(Self::sre),
            0x43 => self.rmw_izx(Self::sre),
            0x53 => self.rmw_izy(Self::sre),
            0x67 => self.rmw_zp(Self::rra),
            0x77 => self.rmw_zpx(Self::rra),
            0x6F => self.rmw_abs(Self::rra),
            0x7F => self.rmw_absx(Self::rra),
            0x7B => self.rmw_absy(Self::rra),
            0x63 => self.rmw_izx(Self::rra),
            0x73 => self.rmw_izy(Self::rra),
            // rmw_absy 补充实现（上方遗漏时兜底不 panic）
            // ---------- ANC / ALR / ARR / AXS / XAA ----------
            0x0B | 0x2B => {
                // ANC：A&=imm，C=N。
                let v = self.fetch8();
                self.and(v);
                self.p = (self.p & !FC) | u8::from(self.p & FN != 0) * FC;
                2
            }
            0x4B => {
                // ALR：A&=imm 后 LSR A。
                let v = self.fetch8();
                self.and(v);
                self.a = self.lsr_val(self.a);
                2
            }
            0x6B => {
                // ARR：A&=imm 后 ROR，V=结果 bit7^bit6，C=移出位。
                let v = self.fetch8();
                self.and(v);
                let r = (self.a >> 1) | ((self.p & FC) << 7);
                self.p = (self.p & !FC) | (self.a & 1);
                let ov = ((r ^ (r << 1)) & 0x80) != 0;
                self.p = (self.p & !FV) | u8::from(ov) * FV;
                self.a = r;
                self.set_zn(r);
                2
            }
            0xCB => {
                // AXS/SBX：X = (A&X) - imm（普通减法）。
                let v = self.fetch8();
                let t = self.a & self.x;
                let r = t.wrapping_sub(v);
                self.p = (self.p & !FC) | u8::from(t >= v) * FC;
                self.x = r;
                self.set_zn(r);
                2
            }
            0x8B => {
                // XAA（不稳定，按 A=X&imm 实现）。
                let v = self.fetch8();
                self.ld_a(self.x & v);
                2
            }
            // ---------- SHA / SHX / SHY / TAS / LAS ----------
            0x93 => {
                // SHA (zp),Y：存 A&X&(高字节+1)。
                let (a, _) = self.am_izy();
                let val = self.a & self.x & ((a >> 8) as u8).wrapping_add(1);
                self.bus.write(a, val);
                6
            }
            0x9F => {
                let (a, _) = self.am_absy();
                let val = self.a & self.x & ((a >> 8) as u8).wrapping_add(1);
                self.bus.write(a, val);
                5
            }
            0x9E => {
                // SHX abs,Y。
                let (a, _) = self.am_absy();
                let val = self.x & ((a >> 8) as u8).wrapping_add(1);
                self.bus.write(a, val);
                5
            }
            0x9C => {
                // SHY abs,X。
                let (a, _) = self.am_absx();
                let val = self.y & ((a >> 8) as u8).wrapping_add(1);
                self.bus.write(a, val);
                5
            }
            0x9B => {
                // TAS abs,Y：SP=A&X，存 SP&(高字节+1)。
                let (a, _) = self.am_absy();
                self.sp = self.a & self.x;
                let val = self.sp & ((a >> 8) as u8).wrapping_add(1);
                self.bus.write(a, val);
                5
            }
            0xBB => {
                // LAS abs,Y：A=X=SP=mem&SP。
                let (a, c) = self.am_absy();
                let v = self.bus.read(a) & self.sp;
                self.a = v;
                self.x = v;
                self.sp = v;
                self.set_zn(v);
                4 + c
            }
            // ---------- 非法 SBC imm ----------
            0xEB => self.op_val(Self::am_imm, 2, Self::sbc),
            // ---------- 非法 NOP ----------
            0x1A | 0x3A | 0x5A | 0x7A | 0xDA | 0xEA | 0xFA => 2, // 单字节 NOP（含官方 EA）
            0x80 | 0x82 | 0x89 | 0xC2 | 0xE2 => { let _ = self.fetch8(); 2 } // NOP imm
            0x04 | 0x44 | 0x64 => { let (a, _) = self.am_zp(); let _ = self.bus.read(a); 3 }
            0x14 | 0x34 | 0x54 | 0x74 | 0xD4 | 0xF4 => { let (a, _) = self.am_zpx(); let _ = self.bus.read(a); 4 }
            0x0C => { let (a, _) = self.am_abs(); let _ = self.bus.read(a); 4 }
            0x1C | 0x3C | 0x5C | 0x7C | 0xDC | 0xFC => {
                let (a, c) = self.am_absx();
                let _ = self.bus.read(a);
                4 + c
            }
            // ---------- JAM/KIL：取指后死循环（pc 停在操作码+1） ----------
            0x02 | 0x12 | 0x22 | 0x32 | 0x42 | 0x52 | 0x62 | 0x72 | 0x92 | 0xB2 | 0xD2
            | 0xF2 => {
                self.halted = true;
                2
            }
            // 256 个 opcode 至此全部显式覆盖（编译器校验穷尽性），
            // JAM/KIL 系列保证任何 opcode 都不 panic。
        }
    }
}

// ---------------------------------------------------------------- 单元测试

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cartridge::parse_ines;
    use crate::mapper::Cartridge;
    use std::cell::RefCell;
    use std::rc::Rc;

    /// 构造 32K PRG 的 NROM 总线（PRG 不足补 0，CHR RAM，无 PPU），
    /// 向量区 $FFFA-$FFFF 直接对应 prg[0x7FFA..]。
    fn make_bus(prg: &[u8]) -> CpuBus<NullPpu> {
        let mut rom = vec![0x4E, 0x45, 0x53, 0x1A, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let mut p = prg.to_vec();
        p.resize(32 * 1024, 0);
        rom.extend_from_slice(&p);
        let cart = Rc::new(RefCell::new(
            Cartridge::from_rom(parse_ines(&rom).unwrap()).unwrap(),
        ));
        CpuBus::new(cart)
    }

    /// 无向量内容的总线（向量区为 0，reset 后 pc=0）。
    fn cpu_blank() -> Cpu {
        Cpu::new(make_bus(&[]))
    }

    /// 程序写入 RAM 从 $0000 执行。
    fn cpu_prog(bytes: &[u8]) -> Cpu {
        let mut cpu = cpu_blank();
        for (i, &b) in bytes.iter().enumerate() {
            cpu.bus.write(i as u16, b);
        }
        cpu.pc = 0;
        cpu
    }

    #[test]
    fn reset_vector_and_cycles() {
        let mut prg = vec![0u8; 0x7FFC];
        prg.push(0x00); // $FFFC
        prg.push(0x90); // $FFFD → 向量 $9000
        let cpu = Cpu::new(make_bus(&prg));
        assert_eq!(cpu.pc, 0x9000);
        assert_eq!(cpu.cycle_total, 7);
        assert_eq!(cpu.sp, 0xFD);
        assert_eq!(cpu.p, 0x24); // I | U
    }

    #[test]
    fn lda_imm_zn_flags() {
        let mut cpu = cpu_prog(&[0xA9, 0x42]);
        assert_eq!(cpu.step(), 2);
        assert_eq!(cpu.a, 0x42);
        assert_eq!(cpu.p & (FZ | FN), 0);
        let mut cpu = cpu_prog(&[0xA9, 0x00]);
        cpu.step();
        assert_ne!(cpu.p & FZ, 0);
        let mut cpu = cpu_prog(&[0xA9, 0x80]);
        cpu.step();
        assert_ne!(cpu.p & FN, 0);
    }

    #[test]
    fn adc_binary_no_bcd() {
        // 0x09 + 0x01 = 0x0A（BCD 会得 0x10）。
        let mut cpu = cpu_prog(&[0xA9, 0x09, 0x69, 0x01]);
        cpu.step();
        assert_eq!(cpu.step(), 2);
        assert_eq!(cpu.a, 0x0A);
        assert_eq!(cpu.p & FC, 0);
        // SED 后结果不变（NES 无十进制模式）。
        let mut cpu = cpu_prog(&[0xF8, 0xA9, 0x09, 0x69, 0x01]);
        cpu.step();
        cpu.step();
        cpu.step();
        assert_eq!(cpu.a, 0x0A);
        // 进位：0xFF + 0x01 + C=0 → 0，C=Z=1。
        let mut cpu = cpu_prog(&[0xA9, 0xFF, 0x69, 0x01]);
        cpu.step();
        cpu.step();
        assert_eq!(cpu.a, 0x00);
        assert_ne!(cpu.p & FC, 0);
        assert_ne!(cpu.p & FZ, 0);
        // 溢出：0x7F + 0x01 → 0x80，V=N=1。
        let mut cpu = cpu_prog(&[0xA9, 0x7F, 0x69, 0x01]);
        cpu.step();
        cpu.step();
        assert_eq!(cpu.a, 0x80);
        assert_ne!(cpu.p & FV, 0);
        assert_ne!(cpu.p & FN, 0);
    }

    #[test]
    fn sbc_binary_and_borrow() {
        // C=1（无借位）：5 - 3 = 2，C=1。
        let mut cpu = cpu_prog(&[0x38, 0xA9, 0x05, 0xE9, 0x03]);
        cpu.step();
        cpu.step();
        cpu.step();
        assert_eq!(cpu.a, 0x02);
        assert_ne!(cpu.p & FC, 0);
        // 借位：0 - 1 = 0xFF，C=0，N=1。
        let mut cpu = cpu_prog(&[0x38, 0xA9, 0x00, 0xE9, 0x01]);
        cpu.step();
        cpu.step();
        cpu.step();
        assert_eq!(cpu.a, 0xFF);
        assert_eq!(cpu.p & FC, 0);
        assert_ne!(cpu.p & FN, 0);
        // SED 不影响 SBC 结果。
        let mut cpu = cpu_prog(&[0xF8, 0x38, 0xA9, 0x50, 0xE9, 0x10]);
        cpu.step();
        cpu.step();
        cpu.step();
        cpu.step();
        assert_eq!(cpu.a, 0x40);
    }

    #[test]
    fn page_cross_extra_cycle_absy_absx() {
        // LDA $00FF,Y：Y=1 跨页 → 5 周期。
        let mut cpu = cpu_prog(&[0xB9, 0xFF, 0x00]);
        cpu.y = 1;
        cpu.bus.write(0x0100, 0x77);
        assert_eq!(cpu.step(), 5);
        assert_eq!(cpu.a, 0x77);
        // 不跨页 → 4 周期。
        let mut cpu = cpu_prog(&[0xB9, 0xFF, 0x00]);
        cpu.bus.write(0x00FF, 0x66);
        assert_eq!(cpu.step(), 4);
        assert_eq!(cpu.a, 0x66);
        // LDA $00FF,X。
        let mut cpu = cpu_prog(&[0xBD, 0xFF, 0x00]);
        cpu.x = 1;
        cpu.bus.write(0x0100, 0x11);
        assert_eq!(cpu.step(), 5);
        // 写指令（STA abs,X）不产生跨页附加周期。
        let mut cpu = cpu_prog(&[0x9D, 0xFF, 0x00]);
        cpu.x = 1;
        assert_eq!(cpu.step(), 5);
        assert_eq!(cpu.bus.read(0x0100), cpu.a);
    }

    #[test]
    fn izy_page_cross() {
        // (zp),Y：指针 $40 → $00FF，Y=1 跨到 $0100 → 基础 5 + 跨页 1 = 6 周期。
        let mut cpu = cpu_prog(&[0xB1, 0x40]);
        cpu.y = 1;
        cpu.bus.write(0x0040, 0xFF);
        cpu.bus.write(0x0041, 0x00);
        cpu.bus.write(0x0100, 0x88);
        assert_eq!(cpu.step(), 6);
        assert_eq!(cpu.a, 0x88);
        // 不跨页 → 5 基础周期。
        let mut cpu = cpu_prog(&[0xB1, 0x40]);
        cpu.bus.write(0x0040, 0x00);
        cpu.bus.write(0x0041, 0x02);
        cpu.bus.write(0x0200, 0x33);
        assert_eq!(cpu.step(), 5);
    }

    #[test]
    fn izx_addressing() {
        // (zp,X)：zp = ($40 + X) & 0xFF。
        let mut cpu = cpu_prog(&[0xA1, 0x40]);
        cpu.x = 1;
        cpu.bus.write(0x0041, 0x78);
        cpu.bus.write(0x0042, 0x00);
        cpu.bus.write(0x0078, 0x5A);
        assert_eq!(cpu.step(), 6);
        assert_eq!(cpu.a, 0x5A);
    }

    #[test]
    fn branch_cycles() {
        // BEQ +2，Z=1，同页 → 3 周期，pc=4。
        let mut cpu = cpu_prog(&[0xF0, 0x02]);
        cpu.p |= FZ;
        assert_eq!(cpu.step(), 3);
        assert_eq!(cpu.pc, 4);
        // Z=0 未跳 → 2 周期。
        let mut cpu = cpu_prog(&[0xF0, 0x02]);
        assert_eq!(cpu.step(), 2);
        assert_eq!(cpu.pc, 2);
        // 放在 $00FD 跳到 $0101 → 跨页 → 4 周期。
        let mut cpu = cpu_blank();
        cpu.bus.write(0x00FD, 0xF0);
        cpu.bus.write(0x00FE, 0x02);
        cpu.pc = 0x00FD;
        cpu.p |= FZ;
        assert_eq!(cpu.step(), 4);
        assert_eq!(cpu.pc, 0x0101);
        // 反向分支跨页（$0102 → $00FE）→ 4 周期。
        let mut cpu = cpu_blank();
        cpu.bus.write(0x0100, 0xF0);
        cpu.bus.write(0x0101, 0xFC); // 回到 $00FE
        cpu.pc = 0x0100;
        cpu.p |= FZ;
        assert_eq!(cpu.step(), 4);
        assert_eq!(cpu.pc, 0x00FE);
    }

    #[test]
    fn jsr_rts_stack() {
        let mut cpu = cpu_prog(&[0x20, 0x00, 0x05]);
        cpu.bus.write(0x0500, 0x60); // RTS
        assert_eq!(cpu.step(), 6);
        assert_eq!(cpu.pc, 0x0500);
        assert_eq!(cpu.sp, 0xFB);
        // 返回地址-1 = $0002（先推 PCH 到 $01FD，再推 PCL 到 $01FC）。
        assert_eq!(cpu.bus.read(0x01FD), 0x00);
        assert_eq!(cpu.bus.read(0x01FC), 0x02);
        assert_eq!(cpu.step(), 6);
        assert_eq!(cpu.pc, 0x0003);
        assert_eq!(cpu.sp, 0xFD);
    }

    #[test]
    fn pha_pla_php_plp() {
        let mut cpu = cpu_prog(&[0xA9, 0x42, 0x48, 0xA9, 0x00, 0x68]);
        cpu.step(); // LDA
        cpu.step(); // PHA → 3 周期
        assert_eq!(cpu.sp, 0xFC);
        cpu.step(); // LDA #0
        assert_ne!(cpu.p & FZ, 0);
        assert_eq!(cpu.step(), 4); // PLA → 4 周期
        assert_eq!(cpu.a, 0x42);
        assert_eq!(cpu.p & FZ, 0);
        // PHP 压栈值含 B|U。
        let mut cpu = cpu_prog(&[0x08]);
        cpu.p = 0x24;
        cpu.step();
        assert_eq!(cpu.bus.read(0x01FD), 0x34);
        // PLP 清 B、置 U。
        let mut cpu = cpu_prog(&[0x28]);
        cpu.bus.write(0x01FD, 0xF0); // B 置位的值
        cpu.sp = 0xFC;
        cpu.step();
        assert_eq!(cpu.p, 0xE0 | FU); // N|V|D|I|U，B 清除
    }

    #[test]
    fn shifts_flags() {
        // ASL A：0x80 → 0，C=Z=1。
        let mut cpu = cpu_prog(&[0xA9, 0x80, 0x0A]);
        cpu.step();
        assert_eq!(cpu.step(), 2);
        assert_eq!(cpu.a, 0x00);
        assert_ne!(cpu.p & FC, 0);
        assert_ne!(cpu.p & FZ, 0);
        // LSR A：0x01 → 0，C=1。
        let mut cpu = cpu_prog(&[0xA9, 0x01, 0x4A]);
        cpu.step();
        cpu.step();
        assert_eq!(cpu.a, 0x00);
        assert_ne!(cpu.p & FC, 0);
        // ROL A 带 C：0x40|C=1 → 0x81，C=0。
        let mut cpu = cpu_prog(&[0x38, 0xA9, 0x40, 0x2A]);
        cpu.step();
        cpu.step();
        cpu.step();
        assert_eq!(cpu.a, 0x81);
        assert_eq!(cpu.p & FC, 0);
        // ROR A：0x01 → 0，C=1。
        let mut cpu = cpu_prog(&[0xA9, 0x01, 0x6A]);
        cpu.step();
        cpu.step();
        assert_eq!(cpu.a, 0x00);
        assert_ne!(cpu.p & FC, 0);
        assert_ne!(cpu.p & FZ, 0);
        // 内存移位：ASL zp 5 周期。
        let mut cpu = cpu_prog(&[0x06, 0x10]);
        cpu.bus.write(0x0010, 0x40);
        assert_eq!(cpu.step(), 5);
        assert_eq!(cpu.bus.read(0x0010), 0x80);
    }

    #[test]
    fn cmp_flags() {
        let mut cpu = cpu_prog(&[0xA9, 0x05, 0xC9, 0x05]);
        cpu.step();
        cpu.step();
        assert_ne!(cpu.p & FZ, 0);
        assert_ne!(cpu.p & FC, 0);
        let mut cpu = cpu_prog(&[0xA9, 0x05, 0xC9, 0x06]);
        cpu.step();
        cpu.step();
        assert_eq!(cpu.p & FC, 0);
        assert_ne!(cpu.p & FN, 0);
        let mut cpu = cpu_prog(&[0xA9, 0x05, 0xC9, 0x04]);
        cpu.step();
        cpu.step();
        assert_ne!(cpu.p & FC, 0);
        assert_eq!(cpu.p & FZ, 0);
    }

    #[test]
    fn bit_flags() {
        let mut cpu = cpu_prog(&[0xA9, 0x00, 0x24, 0x10]);
        cpu.bus.write(0x0010, 0xC0);
        cpu.step();
        cpu.step();
        assert_ne!(cpu.p & FZ, 0);
        assert_ne!(cpu.p & FN, 0);
        assert_ne!(cpu.p & FV, 0);
        // a&M!=0 → Z 清；v bit6=0 → V 清。
        let mut cpu = cpu_prog(&[0xA9, 0xFF, 0x24, 0x10]);
        cpu.bus.write(0x0010, 0x01);
        cpu.step();
        cpu.step();
        assert_eq!(cpu.p & FZ, 0);
        assert_eq!(cpu.p & FV, 0);
    }

    #[test]
    fn jmp_indirect_page_bug() {
        // JMP ($02FF)：高位取自 $0200（页内回卷 bug）。
        let mut cpu = cpu_prog(&[0x6C, 0xFF, 0x02]);
        cpu.bus.write(0x02FF, 0x34);
        cpu.bus.write(0x0200, 0x12);
        assert_eq!(cpu.step(), 5);
        assert_eq!(cpu.pc, 0x1234);
    }

    #[test]
    fn inc_dec_mem_flags() {
        let mut cpu = cpu_prog(&[0xE6, 0x10]);
        cpu.bus.write(0x0010, 0xFF);
        assert_eq!(cpu.step(), 5);
        assert_eq!(cpu.bus.read(0x0010), 0x00);
        assert_ne!(cpu.p & FZ, 0);
        // DEC abs 6 周期，0x01→0x00。
        let mut cpu = cpu_prog(&[0xCE, 0x00, 0x02]);
        cpu.bus.write(0x0200, 0x01);
        assert_eq!(cpu.step(), 6);
        assert_eq!(cpu.bus.read(0x0200), 0x00);
        assert_ne!(cpu.p & FZ, 0);
    }

    #[test]
    fn transfers_stack_pointer() {
        // TAX 置 N。
        let mut cpu = cpu_prog(&[0xA9, 0x80, 0xAA]);
        cpu.step();
        cpu.step();
        assert_eq!(cpu.x, 0x80);
        assert_ne!(cpu.p & FN, 0);
        // TXS 不影响标志。
        let mut cpu = cpu_prog(&[0xA2, 0x80, 0x9A]);
        cpu.step();
        cpu.p = 0x24;
        cpu.step();
        assert_eq!(cpu.sp, 0x80);
        assert_eq!(cpu.p, 0x24);
    }

    #[test]
    fn unofficial_nops() {
        // 单字节 NOP。
        let mut cpu = cpu_prog(&[0x1A]);
        assert_eq!(cpu.step(), 2);
        assert_eq!(cpu.pc, 1);
        // NOP imm。
        let mut cpu = cpu_prog(&[0x80, 0x12]);
        assert_eq!(cpu.step(), 2);
        assert_eq!(cpu.pc, 2);
        // NOP zp / zp,X / abs。
        let mut cpu = cpu_prog(&[0x04, 0x10]);
        assert_eq!(cpu.step(), 3);
        let mut cpu = cpu_prog(&[0x14, 0x10]);
        assert_eq!(cpu.step(), 4);
        let mut cpu = cpu_prog(&[0x0C, 0x00, 0x02]);
        assert_eq!(cpu.step(), 4);
        assert_eq!(cpu.pc, 3);
        // NOP abs,X 跨页 +1。
        let mut cpu = cpu_prog(&[0x1C, 0xFF, 0x00]);
        cpu.x = 1;
        assert_eq!(cpu.step(), 5);
        assert_eq!(cpu.pc, 3);
    }

    #[test]
    fn illegal_lax_sax() {
        let mut cpu = cpu_prog(&[0xA7, 0x10]);
        cpu.bus.write(0x0010, 0x77);
        assert_eq!(cpu.step(), 3);
        assert_eq!(cpu.a, 0x77);
        assert_eq!(cpu.x, 0x77);
        // SAX：存 A&X。
        let mut cpu = cpu_prog(&[0xA9, 0xF0, 0xA2, 0x0F, 0x87, 0x20]);
        cpu.step();
        cpu.step();
        cpu.step();
        assert_eq!(cpu.bus.read(0x0020), 0x00);
    }

    #[test]
    fn illegal_dcp_isb() {
        // DCP：内存减 1 后与 A 比较。mem=5→4，A=4 → Z|C。
        let mut cpu = cpu_prog(&[0xC7, 0x10]);
        cpu.bus.write(0x0010, 0x05);
        cpu.a = 0x04;
        assert_eq!(cpu.step(), 5);
        assert_eq!(cpu.bus.read(0x0010), 0x04);
        assert_ne!(cpu.p & FZ, 0);
        assert_ne!(cpu.p & FC, 0);
        // ISB：内存加 1 后 SBC。mem=0→1，A=5-C=1 → 4。
        let mut cpu = cpu_prog(&[0x38, 0xA9, 0x05, 0xE7, 0x10]);
        cpu.bus.write(0x0010, 0x00);
        cpu.step(); // SEC
        cpu.step(); // LDA
        cpu.step(); // ISB
        assert_eq!(cpu.bus.read(0x0010), 0x01);
        assert_eq!(cpu.a, 0x04);
    }

    #[test]
    fn illegal_slo_rla_sre_rra() {
        // SLO：ASL 后 ORA。mem=0xC0 → 0x80（C=1），A=0|0x80。
        let mut cpu = cpu_prog(&[0x07, 0x10]);
        cpu.bus.write(0x0010, 0xC0);
        cpu.step();
        assert_eq!(cpu.bus.read(0x0010), 0x80);
        assert_eq!(cpu.a, 0x80);
        assert_ne!(cpu.p & FC, 0);
        // RLA：ROL 后 AND。mem=0x40→0x80，A=0xFF&0x80。
        let mut cpu = cpu_prog(&[0xA9, 0xFF, 0x27, 0x10]);
        cpu.bus.write(0x0010, 0x40);
        cpu.step();
        cpu.step();
        assert_eq!(cpu.bus.read(0x0010), 0x80);
        assert_eq!(cpu.a, 0x80);
        // SRE：LSR 后 EOR。mem=0x01→0，C=1，A=0xFF^0=0xFF。
        let mut cpu = cpu_prog(&[0xA9, 0xFF, 0x47, 0x10]);
        cpu.bus.write(0x0010, 0x01);
        cpu.step();
        cpu.step();
        assert_eq!(cpu.bus.read(0x0010), 0x00);
        assert_eq!(cpu.a, 0xFF);
        assert_ne!(cpu.p & FC, 0);
        // RRA：ROR 后 ADC。mem=0x41→0x20（C=1），A=0+0x20+C=0x21。
        let mut cpu = cpu_prog(&[0x67, 0x10]);
        cpu.bus.write(0x0010, 0x41);
        cpu.a = 0x00;
        cpu.step();
        assert_eq!(cpu.bus.read(0x0010), 0x20);
        assert_eq!(cpu.a, 0x21);
    }

    #[test]
    fn illegal_anc_alr_arr_axs() {
        // ANC：A&=imm，C=N。
        let mut cpu = cpu_prog(&[0x0B, 0x80]);
        cpu.a = 0xFF;
        cpu.step();
        assert_eq!(cpu.a, 0x80);
        assert_ne!(cpu.p & FC, 0);
        // ALR：A&=imm 后 LSR。0x07&0x03=0x03 → 0x01，C=1。
        let mut cpu = cpu_prog(&[0x4B, 0x03]);
        cpu.a = 0x07;
        cpu.step();
        assert_eq!(cpu.a, 0x01);
        assert_ne!(cpu.p & FC, 0);
        // ARR：A&=imm 后 ROR。0x0F&0x0F=0x0F，C=0 → 0x07，C=1，V=0。
        let mut cpu = cpu_prog(&[0x6B, 0x0F]);
        cpu.a = 0x0F;
        cpu.step();
        assert_eq!(cpu.a, 0x07);
        assert_ne!(cpu.p & FC, 0);
        assert_eq!(cpu.p & FV, 0);
        // AXS：X=(A&X)-imm。A=0xFF,X=0x07,imm=5 → X=2，C=1。
        let mut cpu = cpu_prog(&[0xCB, 0x05]);
        cpu.a = 0xFF;
        cpu.x = 0x07;
        cpu.step();
        assert_eq!(cpu.x, 0x02);
        assert_ne!(cpu.p & FC, 0);
    }

    #[test]
    fn jam_halt_spin() {
        let mut cpu = cpu_prog(&[0x02, 0xEA]);
        assert_eq!(cpu.step(), 2);
        assert_eq!(cpu.pc, 1);
        assert!(cpu.halted());
        // 死循环空转：pc 不再前进。
        assert_eq!(cpu.step(), 2);
        assert_eq!(cpu.pc, 1);
        assert_eq!(cpu.cycle_total, 7 + 4);
    }

    #[test]
    fn nmi_edge_and_sequence() {
        let mut prg = vec![0u8; 0x7FFA];
        prg.push(0x00); // $FFFA
        prg.push(0x90); // $FFFB → NMI 向量 $9000
        let mut cpu = Cpu::new(make_bus(&prg));
        cpu.bus.write(0x0000, 0xEA); // NOP
        cpu.pc = 0;
        cpu.set_nmi(true);
        assert_eq!(cpu.step(), 7);
        assert_eq!(cpu.pc, 0x9000);
        assert_eq!(cpu.sp, 0xFA);
        // 硬件中断压栈的 P：B=0，U=1（第三次推入 $01FB）。
        assert_eq!(cpu.bus.read(0x01FB), 0x24);
        assert_ne!(cpu.p & FI, 0);
        // 电平保持不再重复触发（边沿检测）。
        cpu.pc = 0;
        assert_eq!(cpu.step(), 2);
        assert_eq!(cpu.pc, 1);
        // 电平再次上升 → 新的 NMI。
        cpu.set_nmi(false);
        cpu.set_nmi(true);
        cpu.pc = 0;
        assert_eq!(cpu.step(), 7);
        assert_eq!(cpu.pc, 0x9000);
    }

    #[test]
    fn irq_masked_by_i_then_fires() {
        let mut prg = vec![0u8; 0x7FFE];
        prg.push(0x00); // $FFFE
        prg.push(0x90); // $FFFF → IRQ 向量 $9000
        let mut cpu = Cpu::new(make_bus(&prg));
        cpu.bus.write(0x0000, 0xEA); // NOP
        cpu.bus.write(0x0001, 0x58); // CLI
        cpu.pc = 0;
        cpu.set_irq(true);
        // I=1：IRQ 被屏蔽，正常执行 NOP。
        assert_eq!(cpu.step(), 2);
        assert_eq!(cpu.pc, 1);
        // CLI 清 I 后，下一条指令前响应 IRQ。
        assert_eq!(cpu.step(), 2);
        assert_eq!(cpu.step(), 7);
        assert_eq!(cpu.pc, 0x9000);
        assert_ne!(cpu.p & FI, 0);
    }

    #[test]
    fn brk_sequence() {
        let mut prg = vec![0u8; 0x7FFE];
        prg.push(0x00); // $FFFE
        prg.push(0x90); // $FFFF
        let mut cpu = Cpu::new(make_bus(&prg));
        cpu.bus.write(0x0000, 0x00); // BRK
        cpu.bus.write(0x0001, 0x11); // 签名字节
        cpu.pc = 0;
        assert_eq!(cpu.step(), 7);
        assert_eq!(cpu.pc, 0x9000);
        assert_eq!(cpu.sp, 0xFA);
        // 推入 PC+2 = $0002：PCH→$01FD，PCL→$01FC，P→$01FB。
        assert_eq!(cpu.bus.read(0x01FD), 0x00);
        assert_eq!(cpu.bus.read(0x01FC), 0x02);
        // BRK 压栈 P 含 B|U。
        assert_eq!(cpu.bus.read(0x01FB), 0x34);
        assert_ne!(cpu.p & FI, 0);
        // 2A03：中断不清 D。
        let mut cpu = Cpu::new(make_bus(&prg));
        cpu.p |= FD;
        cpu.bus.write(0x0000, 0x00);
        cpu.bus.write(0x0001, 0x00);
        cpu.pc = 0;
        cpu.step();
        assert_ne!(cpu.p & FD, 0);
    }

    #[test]
    fn rti_returns() {
        let mut cpu = cpu_prog(&[0x40]);
        cpu.bus.write(0x01FD, 0x24); // P
        cpu.bus.write(0x01FE, 0x34); // PCL
        cpu.bus.write(0x01FF, 0x12); // PCH
        cpu.sp = 0xFC;
        assert_eq!(cpu.step(), 6);
        assert_eq!(cpu.pc, 0x1234);
        assert_eq!(cpu.p, 0x24);
        assert_eq!(cpu.sp, 0xFF);
    }

    #[test]
    fn oam_dma_cycles() {
        let mut cpu = cpu_prog(&[0xEA, 0xEA]); // NOP ×2
        for i in 0..256u16 {
            cpu.bus.write(0x0200 + i, i as u8);
        }
        cpu.bus.write(0x4014, 0x02);
        assert!(cpu.bus.dma_pending());
        // reset 后 cycle_total=7（奇）→ 对齐 +1 → 514 + NOP 2 = 516。
        assert_eq!(cpu.step(), 516);
        assert_eq!(cpu.cycle_total, 7 + 516);
        // DMA 已消费。
        assert_eq!(cpu.bus.take_pending_dma(), None);
        // 下一步恢复正常。
        assert_eq!(cpu.step(), 2);
    }

    #[test]
    fn sta_all_modes() {
        // STA zp / zp,X / abs / (zp,X) / (zp),Y。
        let mut cpu = cpu_prog(&[0xA9, 0x66, 0x85, 0x10]);
        cpu.step();
        assert_eq!(cpu.step(), 3);
        assert_eq!(cpu.bus.read(0x0010), 0x66);
        let mut cpu = cpu_prog(&[0xA9, 0x66, 0x95, 0x10]);
        cpu.x = 2;
        cpu.step();
        assert_eq!(cpu.step(), 4);
        assert_eq!(cpu.bus.read(0x0012), 0x66);
        let mut cpu = cpu_prog(&[0xA9, 0x66, 0x8D, 0x00, 0x02]);
        cpu.step();
        assert_eq!(cpu.step(), 4);
        assert_eq!(cpu.bus.read(0x0200), 0x66);
        let mut cpu = cpu_prog(&[0xA9, 0x66, 0x81, 0x30]);
        cpu.x = 1;
        cpu.bus.write(0x0031, 0x40);
        cpu.bus.write(0x0032, 0x02);
        cpu.step();
        assert_eq!(cpu.step(), 6);
        assert_eq!(cpu.bus.read(0x0240), 0x66);
        let mut cpu = cpu_prog(&[0xA9, 0x66, 0x91, 0x30]);
        cpu.y = 1;
        cpu.bus.write(0x0030, 0xFF);
        cpu.bus.write(0x0031, 0x02);
        cpu.step();
        assert_eq!(cpu.step(), 6); // (zp),Y 写：跨页也不加周期
        assert_eq!(cpu.bus.read(0x0300), 0x66);
    }

    #[test]
    fn ldx_ldy_modes_and_cycles() {
        // LDX abs,Y 跨页 5 周期。
        let mut cpu = cpu_prog(&[0xBE, 0xFF, 0x00]);
        cpu.y = 1;
        cpu.bus.write(0x0100, 0x99);
        assert_eq!(cpu.step(), 5);
        assert_eq!(cpu.x, 0x99);
        // LDY zp 3 周期。
        let mut cpu = cpu_prog(&[0xA4, 0x20]);
        cpu.bus.write(0x0020, 0x44);
        assert_eq!(cpu.step(), 3);
        assert_eq!(cpu.y, 0x44);
    }

    #[test]
    fn all_opcodes_execute_without_panic() {
        // 全 256 个 opcode 各执行一步（RAM 全 0 即 BRK，也能正常返回）。
        let mut cpu = cpu_blank();
        cpu.pc = 0;
        for op in 0..=255u16 {
            cpu.bus.write(0x0000, op as u8);
            cpu.bus.write(0x0001, 0x34);
            cpu.bus.write(0x0002, 0x12);
            cpu.pc = 0;
            cpu.halted = false; // JAM 后允许继续扫描
            let _ = cpu.step();
        }
    }
}
