//! Mapper 抽象与基础实现（Mapper 0/2/3），枚举静态分发，禁止 Box<dyn>。

use crate::cartridge::{Mirroring, ParseError, RomImage};
use crate::fds::FdsCart;

/// 卡带映射接口：CPU 侧与 PPU 侧读写 + 显存镜像配置。
pub trait Mapper {
    /// CPU 读：$4020-$FFFF 区域由 mapper 处理。
    fn cpu_read(&mut self, addr: u16) -> u8;
    /// CPU 写。
    fn cpu_write(&mut self, addr: u16, val: u8);
    /// PPU 读：$0000-$1FFF（CHR）区域由 mapper 处理。
    fn ppu_read(&mut self, addr: u16) -> u8;
    /// PPU 写。
    fn ppu_write(&mut self, addr: u16, val: u8);
    /// 显存镜像方式。
    fn mirroring(&self) -> Mirroring;
    /// IRQ 输出电平（电平触发，CPU 每步轮询）。
    fn irq_line(&mut self) -> bool {
        false
    }
    /// 每 CPU 周期驱动（FDS 磁碟/音频等），返回最新音频输出（供 APU 混合）。
    fn clock_cpu(&mut self, _cycles: u32) -> f32 {
        0.0
    }
    /// 调试：FDS $4032 读计数。
    fn dbg_4032_reads(&mut self) -> u32 {
        0
    }
    /// 调试：FDS 最近一次 $4032 读值。
    fn dbg_4032_value(&mut self) -> u8 {
        0
    }
    /// 调试：FDS irq_line 为 true 的计数。
    fn dbg_irq_true(&mut self) -> u32 {
        0
    }
    /// 调试：FDS 磁盘状态快照 (byte_flag, ctrl, timer_pending)。
    fn dbg_state(&mut self) -> (bool, u8, bool) {
        (false, 0, false)
    }
    /// 序列化 mapper 状态（bank 寄存器 + PRG RAM + CHR RAM）。
    /// 默认无状态（NROM 等）。FDS 暂留空（不做磁碟状态快照）。
    fn save_state(&mut self, _w: &mut crate::savestate::StateWriter) {}
    /// 从存档恢复 mapper 状态。失败时不修改任何字段。
    fn load_state(&mut self, _r: &mut crate::savestate::StateReader) -> Result<(), crate::savestate::StateError> {
        Ok(())
    }
    /// 电池存档 PRG RAM 内容（仅 battery 标志的卡带返回 Some）。
    fn battery_ram(&self) -> Option<&[u8]> {
        None
    }
    /// 回填电池存档 PRG RAM。长度不符返回 Err 且不修改任何字段。
    fn set_battery_ram(&mut self, _data: &[u8]) -> Result<(), String> {
        Ok(())
    }
}

/// 各 mapper 共享的卡带数据（字段私有，仅限本模块操作）。
#[derive(Debug)]
pub struct CartData {
    /// PRG ROM。
    prg: Vec<u8>,
    /// CHR ROM（空表示 CHR RAM）。
    chr_rom: Vec<u8>,
    /// CHR RAM（UxROM 等无 CHR ROM 时为 8KB）。
    chr_ram: Vec<u8>,
    /// PRG RAM，映射 $6000-$7FFF，固定 8KB。
    prg_ram: Vec<u8>,
    /// 镜像方式。
    mirroring: Mirroring,
    /// 电池供电标志（PRG RAM 断电保留，退出时写 .sav）。
    battery: bool,
}

impl CartData {
    /// PRG 固定映射：$8000 起线性映射，不足 32KB 时镜像（NROM 16K 场景）。
    /// wrapping：$4020-$5FFF 等非法区误入时按镜像语义折叠而非 panic。
    fn prg_read(&self, addr: u16) -> u8 {
        self.prg[addr.wrapping_sub(0x8000) as usize % self.prg.len()]
    }
    /// CHR 读：CHR ROM 优先，否则 CHR RAM。
    fn chr_read(&self, addr: u16, rom_offset: usize) -> u8 {
        if self.chr_rom.is_empty() {
            self.chr_ram[addr as usize & 0x1FFF]
        } else {
            self.chr_rom[(rom_offset + (addr as usize & 0x1FFF)) % self.chr_rom.len()]
        }
    }
    /// CHR 写：仅 CHR RAM 可写，ROM 只读。
    fn chr_write(&mut self, addr: u16, val: u8) {
        if self.chr_rom.is_empty() {
            self.chr_ram[addr as usize & 0x1FFF] = val;
        }
    }
    /// PRG RAM（$6000-$7FFF）。
    fn prg_ram_rw(&mut self, addr: u16, val: Option<u8>) -> u8 {
        let i = (addr - 0x6000) as usize & 0x1FFF;
        match val {
            Some(v) => {
                self.prg_ram[i] = v;
                0
            }
            None => self.prg_ram[i],
        }
    }
    /// 8KB bank 数量。
    fn prg_banks16(&self) -> usize {
        (self.prg.len() / (16 * 1024)).max(1)
    }

    /// 序列化可写存储（PRG RAM + CHR RAM）。
    fn save_state(&mut self, w: &mut crate::savestate::StateWriter) {
        w.write_len_prefixed(&self.prg_ram);
        w.write_len_prefixed(&self.chr_ram);
    }

    /// 从存档恢复可写存储。长度不匹配时返回 Err 且不修改任何字段。
    fn load_state(&mut self, r: &mut crate::savestate::StateReader) -> Result<(), crate::savestate::StateError> {
        let prg_ram = r.read_len_prefixed()?;
        let chr_ram = r.read_len_prefixed()?;
        if prg_ram.len() != self.prg_ram.len() {
            return Err(crate::savestate::StateError(format!(
                "PRG RAM 长度不匹配：存档 {} / 当前 {}",
                prg_ram.len(),
                self.prg_ram.len()
            )));
        }
        if chr_ram.len() != self.chr_ram.len() {
            return Err(crate::savestate::StateError(format!(
                "CHR RAM 长度不匹配：存档 {} / 当前 {}",
                chr_ram.len(),
                self.chr_ram.len()
            )));
        }
        self.prg_ram.copy_from_slice(&prg_ram);
        self.chr_ram.copy_from_slice(&chr_ram);
        Ok(())
    }

    /// ROM 身份指纹：PRG 长度 / CHR ROM 长度 / PRG+CHR CRC32。
    /// 用于 load_state 校验存档与当前 ROM 匹配。
    fn identity(&self) -> (u32, u32, u32) {
        let mut all = Vec::with_capacity(self.prg.len() + self.chr_rom.len());
        all.extend_from_slice(&self.prg);
        all.extend_from_slice(&self.chr_rom);
        (
            self.prg.len() as u32,
            self.chr_rom.len() as u32,
            crate::savestate::crc32(&all),
        )
    }
}

/// 卡带：以枚举做静态分发（match 包装而非 Box<dyn>）。
#[derive(Debug)]
pub enum Cartridge {
    /// Mapper 0：NROM。
    Nrom { d: CartData },
    /// Mapper 2：UxROM，prg_bank 为 $8000-$BFFF 的 16K bank 号。
    Uxrom { d: CartData, prg_bank: u8 },
    /// Mapper 3：CNROM，chr_bank 为 8K CHR bank 号。
    Cnrom { d: CartData, chr_bank: u8 },
    /// FDS 磁碟系统（BIOS + 磁碟 + 波表音频）。
    Fds { cart: FdsCart },
}

impl Cartridge {
    /// 从解析后的 ROM 构造卡带，mapper 不支持时返回错误。
    pub fn from_rom(rom: RomImage) -> Result<Cartridge, ParseError> {
        let d = CartData {
            prg: rom.prg_rom,
            chr_rom: rom.chr_rom,
            chr_ram: vec![0u8; if rom.chr_ram_size == 0 { 0 } else { rom.chr_ram_size }],
            prg_ram: vec![0u8; 8 * 1024],
            mirroring: rom.mirroring,
            battery: rom.battery,
        };
        match rom.mapper {
            0 => Ok(Cartridge::Nrom { d }),
            2 => Ok(Cartridge::Uxrom { d, prg_bank: 0 }),
            3 => Ok(Cartridge::Cnrom { d, chr_bank: 0 }),
            m => Err(ParseError(format!("不支持的 mapper 号: {m}"))),
        }
    }

    /// ROM 身份指纹：PRG 长度 / CHR ROM 长度 / CRC32（存档匹配校验用）。
    /// FDS 镜像暂返回 (0, 0, 0)（存档匹配对 FDS 仅做类别一致）。
    pub fn identity(&self) -> (u32, u32, u32) {
        match self {
            Cartridge::Nrom { d } | Cartridge::Uxrom { d, .. } | Cartridge::Cnrom { d, .. } => d.identity(),
            Cartridge::Fds { .. } => (0, 0, 0),
        }
    }
}

impl Mapper for Cartridge {
    fn cpu_read(&mut self, addr: u16) -> u8 {
        match self {
            // NROM：PRG 固定映射（16K 时 $8000-$BFFF 与 $C000-$FFFF 镜像）。
            Cartridge::Nrom { d } => {
                if (0x6000..0x8000).contains(&addr) {
                    d.prg_ram_rw(addr, None)
                } else {
                    d.prg_read(addr)
                }
            }
            // UxROM：$8000-$BFFF 可换 bank，$C000-$FFFF 固定末 bank。
            Cartridge::Uxrom { d, prg_bank } => {
                if (0x6000..0x8000).contains(&addr) {
                    d.prg_ram_rw(addr, None)
                } else if addr < 0xC000 {
                    let base = (*prg_bank as usize % d.prg_banks16()) * 0x4000;
                    d.prg[base + (addr - 0x8000) as usize]
                } else {
                    let last = (d.prg_banks16() - 1) * 0x4000;
                    d.prg[last + (addr - 0xC000) as usize]
                }
            }
            // CNROM：PRG 同 NROM，CHR bank 由写入切换。
            Cartridge::Cnrom { d, .. } => {
                if (0x6000..0x8000).contains(&addr) {
                    d.prg_ram_rw(addr, None)
                } else {
                    d.prg_read(addr)
                }
            }
            // FDS：全部由 FdsCart 处理（寄存器/PRG RAM/BIOS）。
            Cartridge::Fds { cart } => cart.cpu_read(addr),
        }
    }

    fn cpu_write(&mut self, addr: u16, val: u8) {
        match self {
            // NROM：仅 PRG RAM 可写，无 bank 切换。
            Cartridge::Nrom { d } => {
                if (0x6000..0x8000).contains(&addr) {
                    d.prg_ram_rw(addr, Some(val));
                }
            }
            // UxROM：写 $8000-$FFFF 切换 PRG bank（按 bank 总数取模）。
            Cartridge::Uxrom { d, prg_bank } => {
                if (0x6000..0x8000).contains(&addr) {
                    d.prg_ram_rw(addr, Some(val));
                } else if addr >= 0x8000 {
                    *prg_bank = val;
                }
            }
            // CNROM：写 $8000-$FFFF 切换 CHR bank（按 CHR bank 总数取模）。
            Cartridge::Cnrom { d, chr_bank } => {
                if (0x6000..0x8000).contains(&addr) {
                    d.prg_ram_rw(addr, Some(val));
                } else if addr >= 0x8000 {
                    let banks = (d.chr_rom.len() / (8 * 1024)).max(1);
                    *chr_bank = val % banks as u8;
                }
            }
            Cartridge::Fds { cart } => cart.cpu_write(addr, val),
        }
    }

    fn ppu_read(&mut self, addr: u16) -> u8 {
        match self {
            Cartridge::Nrom { d } => d.chr_read(addr, 0),
            Cartridge::Uxrom { d, .. } => d.chr_read(addr, 0),
            Cartridge::Cnrom { d, chr_bank } => d.chr_read(addr, *chr_bank as usize * 0x2000),
            Cartridge::Fds { cart } => cart.ppu_read(addr),
        }
    }

    fn ppu_write(&mut self, addr: u16, val: u8) {
        match self {
            Cartridge::Nrom { d } => d.chr_write(addr, val),
            Cartridge::Uxrom { d, .. } => d.chr_write(addr, val),
            Cartridge::Cnrom { d, .. } => d.chr_write(addr, val),
            Cartridge::Fds { cart } => cart.ppu_write(addr, val),
        }
    }

    fn mirroring(&self) -> Mirroring {
        match self {
            Cartridge::Nrom { d }
            | Cartridge::Uxrom { d, .. }
            | Cartridge::Cnrom { d, .. } => d.mirroring,
            Cartridge::Fds { cart } => cart.mirroring(),
        }
    }

    fn irq_line(&mut self) -> bool {
        match self {
            Cartridge::Fds { cart } => cart.irq_line(),
            _ => false,
        }
    }

    fn clock_cpu(&mut self, cycles: u32) -> f32 {
        match self {
            Cartridge::Fds { cart } => cart.clock_cpu(cycles),
            _ => 0.0,
        }
    }

    fn dbg_4032_reads(&mut self) -> u32 {
        match self {
            Cartridge::Fds { cart } => cart.dbg_4032_reads,
            _ => 0,
        }
    }

    fn dbg_4032_value(&mut self) -> u8 {
        match self {
            Cartridge::Fds { cart } => cart.dbg_4032_value,
            _ => 0,
        }
    }

    fn dbg_irq_true(&mut self) -> u32 {
        match self {
            Cartridge::Fds { cart } => cart.dbg_irq_true,
            _ => 0,
        }
    }

    fn dbg_state(&mut self) -> (bool, u8, bool) {
        match self {
            Cartridge::Fds { cart } => cart.dbg_state,
            _ => (false, 0, false),
        }
    }

    fn save_state(&mut self, w: &mut crate::savestate::StateWriter) {
        match self {
            Cartridge::Nrom { d } => d.save_state(w),
            Cartridge::Uxrom { d, prg_bank } => {
                w.write_u8(*prg_bank);
                d.save_state(w);
            }
            Cartridge::Cnrom { d, chr_bank } => {
                w.write_u8(*chr_bank);
                d.save_state(w);
            }
            Cartridge::Fds { .. } => {} // 磁碟状态暂不做快照（FDS 暂缓）
        }
    }

    fn load_state(&mut self, r: &mut crate::savestate::StateReader) -> Result<(), crate::savestate::StateError> {
        match self {
            Cartridge::Nrom { d } => d.load_state(r),
            Cartridge::Uxrom { d, prg_bank } => {
                let bank = r.read_u8()?;
                d.load_state(r)?;
                *prg_bank = bank;
                Ok(())
            }
            Cartridge::Cnrom { d, chr_bank } => {
                let bank = r.read_u8()?;
                d.load_state(r)?;
                *chr_bank = bank;
                Ok(())
            }
            Cartridge::Fds { .. } => Ok(()),
        }
    }

    fn battery_ram(&self) -> Option<&[u8]> {
        match self {
            Cartridge::Nrom { d } | Cartridge::Uxrom { d, .. } | Cartridge::Cnrom { d, .. } => {
                d.battery.then_some(d.prg_ram.as_slice())
            }
            Cartridge::Fds { .. } => None,
        }
    }

    fn set_battery_ram(&mut self, data: &[u8]) -> Result<(), String> {
        match self {
            Cartridge::Nrom { d } | Cartridge::Uxrom { d, .. } | Cartridge::Cnrom { d, .. } => {
                if !d.battery {
                    return Err("该卡带无电池存档".into());
                }
                if data.len() != d.prg_ram.len() {
                    return Err(format!(
                        "PRG RAM 长度不匹配：存档 {} / 当前 {}",
                        data.len(),
                        d.prg_ram.len()
                    ));
                }
                d.prg_ram.copy_from_slice(data);
                Ok(())
            }
            Cartridge::Fds { .. } => Err("FDS 无电池存档".into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cartridge::parse_ines;

    /// 从头字段直接构造卡带。
    fn make_cart(flags4: u8, flags5: u8, flags6: u8, flags7: u8, fill: u8) -> Cartridge {
        let mut rom = vec![0x4E, 0x45, 0x53, 0x1A, flags4, flags5, flags6, flags7, 0, 0, 0, 0, 0, 0, 0, 0];
        rom.resize(16 + flags4 as usize * 16384 + flags5 as usize * 8192, fill);
        Cartridge::from_rom(parse_ines(&rom).unwrap()).unwrap()
    }

    #[test]
    fn nrom_16k_mirrors() {
        // 1x16K PRG：$8000 与 $C000 镜像同一数据。
        let mut c = make_cart(1, 1, 0, 0, 0x00);
        c.cpu_write(0x8000, 0x42); // NROM 无 bank 切换，此写被忽略
        assert_eq!(c.cpu_read(0x8000), 0x00);
        assert_eq!(c.cpu_read(0xBFFF), 0x00);
        assert_eq!(c.cpu_read(0xC000), 0x00); // 镜像 $8000
        assert_eq!(c.cpu_read(0xFFFF), 0x00); // 镜像 $BFFF
    }

    #[test]
    fn nrom_32k_direct() {
        // 2x16K PRG，各字节填 bank 号以区分区域。
        let mut c = make_cart(2, 1, 0, 0, 0);
        // 手工填数据：bank0 = 0x11, bank1 = 0x22。
        if let Cartridge::Nrom { d } = &mut c {
            d.prg[0] = 0x11;
            d.prg[0x4000] = 0x22;
        }
        assert_eq!(c.cpu_read(0x8000), 0x11);
        assert_eq!(c.cpu_read(0xC000), 0x22); // 32K 直接映射，不镜像
    }

    #[test]
    fn nrom_chr() {
        let mut c = make_cart(1, 1, 0, 0, 0x77);
        assert_eq!(c.ppu_read(0x1234), 0x77); // CHR ROM 只读
        c.ppu_write(0x0000, 0x99);
        assert_eq!(c.ppu_read(0x0000), 0x77);
    }

    #[test]
    fn prg_ram_rw() {
        let mut c = make_cart(2, 1, 0, 0, 0);
        c.cpu_write(0x6000, 0x5A);
        assert_eq!(c.cpu_read(0x6000), 0x5A);
        assert_eq!(c.cpu_read(0x7FFF), 0x00);
        // 镜像区（$6000+0x2000）同存储。
        c.cpu_write(0x8000, 0xFF); // 不影响 PRG RAM
        assert_eq!(c.cpu_read(0x6000), 0x5A);
    }

    #[test]
    fn uxrom_bank_switch() {
        // 8x16K PRG，无 CHR ROM → CHR RAM。bank i 填 i。
        let mut c = make_cart(8, 0, 0x20, 0x00, 0);
        if let Cartridge::Uxrom { d, .. } = &mut c {
            for (i, b) in d.prg.iter_mut().enumerate() {
                *b = (i / 0x4000) as u8;
            }
        }
        // 初始 bank 0；$C000 固定末 bank（7）。
        assert_eq!(c.cpu_read(0x8000), 0);
        assert_eq!(c.cpu_read(0xC000), 7);
        // 写 $8000 换 bank。
        c.cpu_write(0x8000, 3);
        assert_eq!(c.cpu_read(0x8000), 3);
        assert_eq!(c.cpu_read(0xBFFF), 3);
        assert_eq!(c.cpu_read(0xC000), 7); // 固定不变
        // bank 号按 bank 总数取模：写 0xFF → bank 7。
        c.cpu_write(0xFFFF, 0xFF);
        assert_eq!(c.cpu_read(0x8000), 7);
        assert_eq!(c.cpu_read(0xC000), 7);
    }

    #[test]
    fn uxrom_chr_ram() {
        let mut c = make_cart(4, 0, 0x20, 0x00, 0);
        c.ppu_write(0x0100, 0xAB); // CHR RAM 可写
        assert_eq!(c.ppu_read(0x0100), 0xAB);
        // 换 bank 不影响 CHR RAM。
        c.cpu_write(0x8000, 2);
        assert_eq!(c.ppu_read(0x0100), 0xAB);
    }

    #[test]
    fn cnrom_chr_switch() {
        // 1x16K PRG + 4x8K CHR，bank i 填 i（mapper 3 → flag6 高 nibble=3）。
        let mut c = make_cart(1, 4, 0x30, 0x00, 0);
        if let Cartridge::Cnrom { d, .. } = &mut c {
            for (i, b) in d.chr_rom.iter_mut().enumerate() {
                *b = (i / 0x2000) as u8;
            }
        }
        assert_eq!(c.ppu_read(0x0000), 0);
        c.cpu_write(0x8000, 2);
        assert_eq!(c.ppu_read(0x0000), 2);
        assert_eq!(c.ppu_read(0x1FFF), 2);
        // 写入不影响 PRG。
        assert_eq!(c.cpu_read(0x8000), 0);
        // bank 号按 CHR bank 总数取模。
        c.cpu_write(0x8000, 9);
        assert_eq!(c.ppu_read(0x0000), 1);
        // CHR ROM 只读。
        c.ppu_write(0x0000, 0xEE);
        assert_eq!(c.ppu_read(0x0000), 1);
    }

    #[test]
    fn mirroring_passthrough_and_unsupported() {
        let c = make_cart(1, 1, 0x01, 0, 0);
        assert_eq!(c.mirroring(), Mirroring::Vertical);
        // mapper 4 (MMC3) 本期不支持。
        let mut rom = vec![0x4E, 0x45, 0x53, 0x1A, 2, 1, 0x40, 0x00, 0, 0, 0, 0, 0, 0, 0, 0];
        rom.resize(16 + 32768 + 8192, 0);
        assert!(Cartridge::from_rom(parse_ines(&rom).unwrap()).is_err());
    }
}
