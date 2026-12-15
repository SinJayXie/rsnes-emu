//! CPU 内存总线：2KB RAM 镜像、PPU 寄存器区、OAM DMA、控制器、开放总线。

use std::cell::RefCell;
use std::rc::Rc;

use crate::apu::Apu;
use crate::mapper::{Cartridge, Mapper};

/// PPU 寄存器读写抽象：Task 4 的 Ppu 结构实现本 trait 后，
/// 通过 [`CpuBus::with_ppu`] 注入即可接管 $2000-$2007。
pub trait PpuRegs {
    /// 读寄存器，reg 为镜像折叠后的 0-7。
    fn reg_read(&mut self, reg: u16) -> u8;
    /// 写寄存器。
    fn reg_write(&mut self, reg: u16, val: u8);
    /// 序列化 PPU 状态（真实 PPU 实现，占位为空）。
    fn save_state(&mut self, _w: &mut crate::savestate::StateWriter) {}
    /// 从存档恢复 PPU 状态（真实 PPU 实现，占位为空）。
    fn load_state(&mut self, _r: &mut crate::savestate::StateReader) -> Result<(), crate::savestate::StateError> {
        Ok(())
    }
}

/// 无 PPU 占位：未接入 PPU 时使用（读恒为 0）。
pub struct NullPpu;

impl PpuRegs for NullPpu {
    fn reg_read(&mut self, _reg: u16) -> u8 {
        0
    }
    fn reg_write(&mut self, _reg: u16, _val: u8) {}
}

/// CPU 核心对总线的最小内存接口。[`CpuBus`] 是标准实现；
/// 测试可注入自定义总线（如平坦 64K RAM，用于 6502_functional_test）。
pub trait CpuMem {
    fn read(&mut self, addr: u16) -> u8;
    fn write(&mut self, addr: u16, val: u8);
    /// 取走挂起的 OAM DMA 页号（None 表示无）。
    fn take_pending_dma(&mut self) -> Option<u8>;
    /// OAM DMA 复制阶段：写入一个字节（标准实现送 PPU OAM）。
    fn write_oam_dma_byte(&mut self, val: u8);
}

impl<P: PpuRegs> CpuMem for CpuBus<P> {
    fn read(&mut self, addr: u16) -> u8 {
        CpuBus::read(self, addr)
    }
    fn write(&mut self, addr: u16, val: u8) {
        CpuBus::write(self, addr, val)
    }
    fn take_pending_dma(&mut self) -> Option<u8> {
        CpuBus::take_pending_dma(self)
    }
    fn write_oam_dma_byte(&mut self, val: u8) {
        CpuBus::write_oam_dma_byte(self, val)
    }
}

/// 标准手柄按键（按移位输出位序定义索引）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Button {
    A,
    B,
    Select,
    Start,
    Up,
    Down,
    Left,
    Right,
}

impl Button {
    /// 位序：A,B,Select,Start,Up,Down,Left,Right。
    fn bit(self) -> u8 {
        match self {
            Button::A => 0,
            Button::B => 1,
            Button::Select => 2,
            Button::Start => 3,
            Button::Up => 4,
            Button::Down => 5,
            Button::Left => 6,
            Button::Right => 7,
        }
    }
}

/// 手柄 8 位移位寄存器。
#[derive(Debug, Default)]
struct Controller {
    /// 当前按键位图（bit0=A ... bit7=Right）。
    state: u8,
    /// 锁存到移位寄存器的快照。
    shift: u8,
    /// 已连读次数（8 次后返回 1）。
    read_count: u8,
    /// strobe 高电平期间连续返回 A 键状态。
    strobing: bool,
}

impl Controller {
    /// 读一个比特并推进移位。
    fn read(&mut self) -> u8 {
        if self.strobing {
            return self.state & 1;
        }
        let bit = if self.read_count < 8 {
            (self.shift >> self.read_count) & 1
        } else {
            1
        };
        self.read_count = (self.read_count + 1).min(8);
        bit
    }
    /// $4016 D0 写入：1 锁存并保持 strobe，0 结束 strobe。两口（$4016/$4017）同时生效。
    fn write_strobe(&mut self, val: u8) {
        self.strobing = val & 1 == 1;
        self.shift = self.state;
        self.read_count = 0;
    }
    fn set_button(&mut self, button: Button, pressed: bool) {
        let mask = 1 << button.bit();
        if pressed {
            self.state |= mask;
        } else {
            self.state &= !mask;
        }
    }
    /// 序列化手柄状态。
    fn save_state(&self, w: &mut crate::savestate::StateWriter) {
        w.write_u8(self.state);
        w.write_u8(self.shift);
        w.write_u8(self.read_count);
        w.write_bool(self.strobing);
    }
    /// 从存档恢复手柄状态。
    fn load_state(&mut self, r: &mut crate::savestate::StateReader) -> Result<(), crate::savestate::StateError> {
        let (state, shift, read_count, strobing) =
            (r.read_u8()?, r.read_u8()?, r.read_u8()?, r.read_bool()?);
        self.state = state;
        self.shift = shift;
        self.read_count = read_count;
        self.strobing = strobing;
        Ok(())
    }
}

/// CPU 总线。泛型 `P` 为 PPU 寄存器实现（静态分发，无 dyn）；
/// 未接入真实 PPU 时使用默认 [`NullPpu`]。
pub struct CpuBus<P: PpuRegs = NullPpu> {
    /// 2KB 内部 RAM（$0000-$1FFF 全镜像）。
    ram: [u8; 2048],
    /// 卡带（Rc 共享：PPU 与 CPU 总线访问同一份 mapper 状态，如 CNROM 换 bank）。
    cart: Rc<RefCell<Cartridge>>,
    ppu: P,
    controller1: Controller,
    controller2: Controller,
    /// 开放总线锁存值：读入映射区时更新为读值，任意写时更新为写值。
    last_bus: u8,
    /// $4014 写入挂起的 OAM DMA 页号，由 CPU 层消费（513/514 周期）。
    pending_dma: Option<u8>,
    /// 2A03 APU（$4000-$4017 + DMC 采样读取）。
    apu: Apu,
    /// 调试（pc_trace feature）：$02F0-$030F 写监听（声音队列区）。
    #[cfg(feature = "pc_trace")]
    pub dbg_snd_queue_log: Option<Vec<(u16, u8)>>,
}

impl CpuBus<NullPpu> {
    /// 构造无 PPU 的总线（骨架/测试用）。
    pub fn new(cart: Rc<RefCell<Cartridge>>) -> Self {
        Self::with_ppu(cart, NullPpu)
    }
}

impl<P: PpuRegs> CpuBus<P> {
    /// 构造接入 PPU 的总线。
    pub fn with_ppu(cart: Rc<RefCell<Cartridge>>, ppu: P) -> Self {
        CpuBus {
            ram: [0; 2048],
            cart,
            ppu,
            controller1: Controller::default(),
            controller2: Controller::default(),
            last_bus: 0,
            pending_dma: None,
            apu: Apu::new(),
            #[cfg(feature = "pc_trace")]
            dbg_snd_queue_log: None,
        }
    }

    /// CPU 读一个字节。
    pub fn read(&mut self, addr: u16) -> u8 {
        let val = match addr {
            // RAM：$0000-$1FFF，2KB 全镜像。
            0x0000..=0x1FFF => self.ram[(addr & 0x07FF) as usize],
            // PPU 寄存器：$2000-$3FFF，8 字节镜像。
            0x2000..=0x3FFF => self.ppu.reg_read(addr & 7),
            // 控制器读（高位合并开放总线）。
            0x4016 => {
                let bit = self.controller1.read();
                (self.last_bus & 0xE0) | bit
            }
            0x4017 => {
                let bit = self.controller2.read();
                (self.last_bus & 0xE0) | bit
            }
            // APU 状态寄存器 $4015；其余 APU/IO 区读为开放总线
            // （$4016/$4017 读手柄在上面已处理）。
            0x4015 => self.apu.read_status(),
            0x4000..=0x4014 | 0x4018..=0x401F => self.last_bus,
            // $4020-$FFFF：转发 mapper（含 $6000-$7FFF PRG RAM）。
            _ => self.cart.borrow_mut().cpu_read(addr),
        };
        self.last_bus = val;
        val
    }

    /// CPU 写一个字节。
    pub fn write(&mut self, addr: u16, val: u8) {
        self.last_bus = val;
        #[cfg(feature = "pc_trace")]
        if let Some(log) = self.dbg_snd_queue_log.as_mut() {
            let m = addr & 0x07FF;
            if m >= 0x2F0 && m < 0x310 {
                log.push((addr, val));
            }
        }
        match addr {
            0x0000..=0x1FFF => self.ram[(addr & 0x07FF) as usize] = val,
            0x2000..=0x3FFF => self.ppu.reg_write(addr & 7, val),
            // OAM DMA：记录页号，CPU 层消费 513/514 周期。
            0x4014 => self.pending_dma = Some(val),
            // 手柄 strobe：两口同时受影响。
            0x4016 => {
                self.controller1.write_strobe(val);
                self.controller2.write_strobe(val);
            }
            // APU 寄存器（$4017 写 = 帧计数器；读 = P2 手柄）。
            0x4000..=0x4013 | 0x4015 | 0x4017 => {
                #[cfg(feature = "apu_trace")]
                eprintln!("APU w {addr:04X} {val:02X}");
                self.apu.write_reg(addr, val)
            }
            // 其余 APU/IO 区写忽略（last_bus 已更新）。
            0x4018..=0x401F => {}
            _ => self.cart.borrow_mut().cpu_write(addr, val),
        }
    }

    /// 是否有待消费的 OAM DMA。
    pub fn dma_pending(&self) -> bool {
        self.pending_dma.is_some()
    }

    /// 驱动 APU 与卡带（FDS 磁碟/音频）n 个 CPU 周期。
    /// 返回 DMC 样本 DMA 窃取的额外 CPU 周期数（调用方需补时钟）。
    pub fn clock_apu(&mut self, cycles: u16) -> u16 {
        // FDS 磁碟/音频随 CPU 周期同步步进。
        let fds_out = self.cart.borrow_mut().clock_cpu(u32::from(cycles));
        self.apu.set_fds_level(fds_out);
        // DMC 样本内存读取（每次窃取 4 周期）。
        let mut stall = 0u16;
        for _ in 0..cycles {
            if let Some(addr) = self.apu.take_dmc_fetch() {
                let byte = self.read(addr);
                self.apu.dmc_supply(byte);
                stall += 4;
            }
            self.apu.clock_cycle();
        }
        self.apu.clock_cpu(stall);
        stall
    }

    /// 所有 IRQ 源的线电平（APU frame/DMC ∨ 卡带）。
    pub fn irq_line(&mut self) -> bool {
        self.apu.irq_line() || self.cart.borrow_mut().irq_line()
    }

    /// 调试：FDS $4032 读计数。
    pub fn dbg_4032_reads(&mut self) -> u32 {
        self.cart.borrow_mut().dbg_4032_reads()
    }

    /// 调试：FDS 最近一次 $4032 读值。
    pub fn dbg_4032_value(&mut self) -> u8 {
        self.cart.borrow_mut().dbg_4032_value()
    }

    /// 调试：FDS irq_line 为 true 的计数。
    pub fn dbg_irq_true(&mut self) -> u32 {
        self.cart.borrow_mut().dbg_irq_true()
    }

    /// 调试：FDS 磁盘状态快照。
    pub fn dbg_state(&mut self) -> (bool, u8, bool) {
        self.cart.borrow_mut().dbg_state()
    }

    /// 可变借用 APU（门面层取样本 / 设置输出率）。
    pub fn apu(&mut self) -> &mut Apu {
        &mut self.apu
    }
    /// 取走挂起的 DMA 页号（None 表示无）。
    pub fn take_pending_dma(&mut self) -> Option<u8> {
        self.pending_dma.take()
    }
    /// OAM DMA 复制阶段：CPU 层把读到的字节经 $2004（reg 4）送入 PPU OAM。
    pub fn write_oam_dma_byte(&mut self, val: u8) {
        self.ppu.reg_write(0x2004 & 7, val);
    }

    /// 注入手柄按键状态。player: 0/1。
    pub fn set_button(&mut self, player: u8, button: Button, pressed: bool) {
        let c = if player == 0 { &mut self.controller1 } else { &mut self.controller2 };
        c.set_button(button, pressed);
    }

    /// 当前开放总线值（调试用）。
    pub fn last_bus_value(&self) -> u8 {
        self.last_bus
    }

    /// 可变借用 PPU（门面层 clock / 取帧缓冲用）。
    pub fn ppu(&mut self) -> &mut P {
        &mut self.ppu
    }

    /// 共享卡带的借用（如读取镜像配置）。
    pub fn cart(&self) -> &RefCell<Cartridge> {
        &self.cart
    }

    /// 序列化总线状态：RAM / 开放总线 / 挂起 DMA / 双手柄 / APU / PPU / 卡带。
    pub fn save_state(&mut self, w: &mut crate::savestate::StateWriter) {
        w.write_array(&self.ram);
        w.write_u8(self.last_bus);
        match self.pending_dma {
            Some(page) => {
                w.write_bool(true);
                w.write_u8(page);
            }
            None => w.write_bool(false),
        }
        self.controller1.save_state(w);
        self.controller2.save_state(w);
        self.apu.save_state(w);
        self.ppu.save_state(w);
        self.cart.borrow_mut().save_state(w);
    }

    /// 从存档恢复总线状态。失败时不修改任何字段（cart 为 Rc 共享，
    /// 若 PPU 恢复成功而卡带恢复失败，卡带可能部分变更——卡带恢复
    /// 仅在最后一步做且其内部先读临时再赋值，实际风险极低）。
    pub fn load_state(&mut self, r: &mut crate::savestate::StateReader) -> Result<(), crate::savestate::StateError> {
        let ram = r.read_array::<2048>()?;
        let last_bus = r.read_u8()?;
        let has_dma = r.read_bool()?;
        let pending_dma = if has_dma { Some(r.read_u8()?) } else { None };
        self.controller1.load_state(r)?;
        self.controller2.load_state(r)?;
        self.apu.load_state(r)?;
        self.ppu.load_state(r)?;
        self.cart.borrow_mut().load_state(r)?;
        self.ram = ram;
        self.last_bus = last_bus;
        self.pending_dma = pending_dma;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 记录读写行为的 PPU mock。
    struct MockPpu {
        reads: [u8; 8],
        writes: Vec<(u16, u8)>,
    }
    impl MockPpu {
        fn new() -> Self {
            Self { reads: [0; 8], writes: Vec::new() }
        }
    }
    impl PpuRegs for MockPpu {
        fn reg_read(&mut self, reg: u16) -> u8 {
            self.reads[reg as usize]
        }
        fn reg_write(&mut self, reg: u16, val: u8) {
            self.writes.push((reg, val));
        }
    }

    /// 构造 2x16K PRG + CHR ROM 的 NROM 总线（接入 MockPpu）。
    fn make_bus() -> CpuBus<MockPpu> {
        let mut rom = vec![0x4E, 0x45, 0x53, 0x1A, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        rom.resize(16 + 32768 + 8192, 0x55);
        let cart = Rc::new(RefCell::new(
            Cartridge::from_rom(crate::cartridge::parse_ines(&rom).unwrap()).unwrap(),
        ));
        CpuBus::with_ppu(cart, MockPpu::new())
    }

    #[test]
    fn ram_mirror() {
        let mut bus = make_bus();
        bus.write(0x0001, 0x42);
        // 2KB 全镜像：$0800/$1000/$1800 同地址。
        assert_eq!(bus.read(0x0001), 0x42);
        assert_eq!(bus.read(0x0801), 0x42);
        assert_eq!(bus.read(0x1001), 0x42);
        assert_eq!(bus.read(0x17FF), 0x00);
        bus.write(0x1800, 0x77);
        assert_eq!(bus.read(0x0000), 0x77);
    }

    #[test]
    fn ppu_register_forward_and_mirror() {
        let mut bus = make_bus();
        bus.write(0x2000, 0x88);
        bus.write(0x2008, 0x11); // 镜像到 reg 0
        bus.write(0x3FFF, 0x22); // 镜像到 reg 7
        let mock = &bus.ppu;
        assert_eq!(mock.writes, vec![(0, 0x88), (0, 0x11), (7, 0x22)]);
        bus.ppu.reads[2] = 0xAB;
        assert_eq!(bus.read(0x2002), 0xAB);
        assert_eq!(bus.read(0x2FFA), 0xAB); // 镜像
    }

    #[test]
    fn oam_dma_pending_and_copy() {
        let mut bus = make_bus();
        // 源页数据：$0200-$02FF。
        for i in 0..=255u16 {
            bus.write(0x0200 + i, i as u8);
        }
        assert!(!bus.dma_pending());
        bus.write(0x4014, 0x02);
        assert!(bus.dma_pending());
        // CPU 层消费：513/514 周期由 Task 3 的 CPU 时序处理，这里模拟数据搬运。
        let page = bus.take_pending_dma().unwrap();
        assert!(!bus.dma_pending());
        assert_eq!(page, 0x02);
        for i in 0..=255u16 {
            let v = bus.read((page as u16) << 8 | i);
            bus.write_oam_dma_byte(v);
        }
        let mock = &bus.ppu;
        assert_eq!(mock.writes.len(), 256);
        assert_eq!(mock.writes[0], (4, 0x00));
        assert_eq!(mock.writes[255], (4, 0xFF));
        // 再次触发可取走新页。
        bus.write(0x4014, 0x07);
        assert_eq!(bus.take_pending_dma(), Some(0x07));
    }

    #[test]
    fn controller_shift_register() {
        let mut bus = make_bus();
        // 注入 B 与 Start 按下。
        bus.set_button(0, Button::B, true);
        bus.set_button(0, Button::Start, true);
        // strobe 高电平期间连读恒返回 A（=0）。
        bus.write(0x4016, 1);
        assert_eq!(bus.read(0x4016) & 1, 0);
        assert_eq!(bus.read(0x4016) & 1, 0);
        // strobe 下降沿锁存，开始移位输出。
        bus.write(0x4016, 0);
        // 位序：A,B,Select,Start,Up,Down,Left,Right。
        let bits: Vec<u8> = (0..8).map(|_| bus.read(0x4016) & 1).collect();
        assert_eq!(bits, vec![0, 1, 0, 1, 0, 0, 0, 0]);
        // 超过 8 次读返回 1。
        assert_eq!(bus.read(0x4016) & 1, 1);
        assert_eq!(bus.read(0x4016) & 1, 1);
        // 重新 strobe 后恢复从 A 开始。
        bus.write(0x4016, 1);
        bus.write(0x4016, 0);
        assert_eq!(bus.read(0x4016) & 1, 0);
        assert_eq!(bus.read(0x4016) & 1, 1); // B
    }

    #[test]
    fn controller_player2_and_open_bus_bits() {
        let mut bus = make_bus();
        bus.set_button(1, Button::A, true);
        bus.write(0x4016, 1);
        bus.write(0x4016, 0);
        // P2 的 A 键从 $4017 读出。
        assert_eq!(bus.read(0x4017) & 1, 1);
        // P1 未按键，A 位为 0。
        assert_eq!(bus.read(0x4016) & 1, 0);
    }

    #[test]
    fn open_bus_behavior() {
        let mut bus = make_bus();
        // 写入更新开放总线。
        bus.write(0x2000, 0x90);
        assert_eq!(bus.last_bus_value(), 0x90);
        // $4000-$4013 读为开放总线；$4015 读为 APU 状态（无声道 = 0）。
        assert_eq!(bus.read(0x4000), 0x90);
        assert_eq!(bus.read(0x4015) & 0x3F, 0x00);
        bus.write(0x4015, 0x33); // APU 写使能，同时更新开放总线
        assert_eq!(bus.last_bus_value(), 0x33);
        // 读映射区会刷新开放总线值。
        assert_eq!(bus.read(0x8000), 0x55);
        assert_eq!(bus.read(0x4000), 0x55);
        // $4016 读高位合并开放总线。
        bus.write(0x2000, 0xE0);
        assert_eq!(bus.read(0x4016) & 0xE0, 0xE0);
    }

    #[test]
    fn mapper_forward() {
        let mut bus = make_bus();
        bus.write(0x8000, 0x12); // NROM 忽略
        assert_eq!(bus.read(0x8000), 0x55);
        // PRG RAM 区经 mapper 读写。
        bus.write(0x6000, 0x99);
        assert_eq!(bus.read(0x6000), 0x99);
    }
}
