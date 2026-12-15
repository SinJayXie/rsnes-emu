//! PPU 显存总线：VRAM 镜像（水平/垂直/四屏）、palette RAM 与 $3F10 系镜像 hack。

use crate::cartridge::Mirroring;
use crate::mapper::{Cartridge, Mapper};

/// PPU 14 位地址空间总线。
pub struct PpuBus {
    /// 2KB 板载显存（水平/垂直镜像时使用）。
    vram: [u8; 2048],
    /// 四屏镜像时的 4KB 卡带显存。
    four_screen_vram: [u8; 4096],
    /// 32 字节调色板 RAM。
    palette: [u8; 32],
    mirroring: Mirroring,
}

impl PpuBus {
    /// 按镜像方式构造。
    pub fn new(mirroring: Mirroring) -> Self {
        PpuBus {
            vram: [0; 2048],
            four_screen_vram: [0; 4096],
            palette: [0; 32],
            mirroring,
        }
    }

    /// PPU 总线读（$0000-$3FFF）。
    pub fn read(&mut self, addr: u16, cart: &mut Cartridge) -> u8 {
        let addr = addr & 0x3FFF;
        match addr {
            // CHR（pattern 表）：转发 mapper。
            0x0000..=0x1FFF => cart.ppu_read(addr),
            // palette：$3F00-$3FFF，32 字节镜像。
            0x3F00..=0x3FFF => self.palette[Self::palette_index(addr)],
            // 命名表：$2000-$2EFF 与其镜像 $3000-$3EFF。
            _ => {
                let nt = if addr >= 0x3000 { addr - 0x1000 } else { addr };
                self.vram_read(nt)
            }
        }
    }

    /// PPU 总线写。
    pub fn write(&mut self, addr: u16, val: u8, cart: &mut Cartridge) {
        let addr = addr & 0x3FFF;
        match addr {
            0x0000..=0x1FFF => cart.ppu_write(addr, val),
            0x3F00..=0x3FFF => self.palette[Self::palette_index(addr)] = val,
            _ => {
                let nt = if addr >= 0x3000 { addr - 0x1000 } else { addr };
                self.vram_write(nt, val)
            }
        }
    }

    pub fn mirroring(&self) -> Mirroring {
        self.mirroring
    }

    /// 调试：palette RAM 快照。
    pub fn dbg_palette(&self) -> [u8; 32] {
        self.palette
    }

    /// 命名表地址 → VRAM 下标（addr 已折叠到 $2000-$2EFF）。
    fn vram_index(&self, addr: u16) -> usize {
        match self.mirroring {
            // 四屏：4KB 独立显存，直接索引。
            Mirroring::FourScreen => (addr & 0x0FFF) as usize,
            // 水平：$2000/$2400 同屏（A11 选择），$2800/$2C00 同屏。
            Mirroring::Horizontal => {
                (((addr >> 11) & 1) as usize) * 0x400 + (addr & 0x3FF) as usize
            }
            // 垂直：$2000/$2800 同屏（A10 选择），$2400/$2C00 同屏。
            Mirroring::Vertical => (((addr >> 10) & 1) as usize) * 0x400 + (addr & 0x3FF) as usize,
        }
    }

    fn vram_read(&self, addr: u16) -> u8 {
        let i = self.vram_index(addr);
        match self.mirroring {
            Mirroring::FourScreen => self.four_screen_vram[i],
            _ => self.vram[i],
        }
    }

    fn vram_write(&mut self, addr: u16, val: u8) {
        let i = self.vram_index(addr);
        match self.mirroring {
            Mirroring::FourScreen => self.four_screen_vram[i] = val,
            _ => self.vram[i] = val,
        }
    }

    /// palette 下标：$3F10/$3F14/$3F18/$3F1C 镜像到 $3F00/$3F04/$3F08/$3F0C，
    /// 其余按 32 字节取模（$3F20-$3FFF 镜像）。
    fn palette_index(addr: u16) -> usize {
        let i = (addr & 0x1F) as usize;
        if i & 0x13 == 0x10 {
            i - 0x10
        } else {
            i
        }
    }

    /// 序列化 VRAM / palette。
    pub fn save_state(&mut self, w: &mut crate::savestate::StateWriter) {
        w.write_array(&self.vram);
        w.write_array(&self.four_screen_vram);
        w.write_array(&self.palette);
    }

    /// 从存档恢复 VRAM / palette。
    pub fn load_state(&mut self, r: &mut crate::savestate::StateReader) -> Result<(), crate::savestate::StateError> {
        let vram = r.read_array::<2048>()?;
        let fs = r.read_array::<4096>()?;
        let pal = r.read_array::<32>()?;
        self.vram = vram;
        self.four_screen_vram = fs;
        self.palette = pal;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造 1x16K PRG + 1x8K CHR ROM（内容 0x55）的 NROM。
    fn make_cart() -> Cartridge {
        let mut rom = vec![0x4E, 0x45, 0x53, 0x1A, 1, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        rom.resize(16 + 16384 + 8192, 0x55);
        Cartridge::from_rom(crate::cartridge::parse_ines(&rom).unwrap()).unwrap()
    }

    #[test]
    fn vertical_mirroring() {
        // 垂直镜像：$2000 与 $2800 同一物理页，$2400 与 $2C00 同一物理页。
        let mut bus = PpuBus::new(Mirroring::Vertical);
        let mut cart = make_cart();
        bus.write(0x2000, 0x11, &mut cart);
        bus.write(0x2400, 0x22, &mut cart);
        assert_eq!(bus.read(0x2800, &mut cart), 0x11);
        assert_eq!(bus.read(0x2C00, &mut cart), 0x22);
        assert_ne!(bus.read(0x2000, &mut cart), bus.read(0x2400, &mut cart));
        // 页内偏移同样镜像。
        bus.write(0x23FF, 0x33, &mut cart);
        assert_eq!(bus.read(0x2BFF, &mut cart), 0x33);
    }

    #[test]
    fn horizontal_mirroring() {
        // 水平镜像：$2000 与 $2400 同一物理页，$2800 与 $2C00 同一物理页。
        let mut bus = PpuBus::new(Mirroring::Horizontal);
        let mut cart = make_cart();
        bus.write(0x2000, 0x11, &mut cart);
        bus.write(0x2800, 0x22, &mut cart);
        assert_eq!(bus.read(0x2400, &mut cart), 0x11);
        assert_eq!(bus.read(0x2C00, &mut cart), 0x22);
        assert_ne!(bus.read(0x2000, &mut cart), bus.read(0x2800, &mut cart));
    }

    #[test]
    fn four_screen_vram() {
        // 四屏：4 个命名表页完全独立。
        let mut bus = PpuBus::new(Mirroring::FourScreen);
        let mut cart = make_cart();
        for (i, base) in [0x2000u16, 0x2400, 0x2800, 0x2C00].iter().enumerate() {
            bus.write(*base, i as u8 + 1, &mut cart);
        }
        assert_eq!(bus.read(0x2000, &mut cart), 1);
        assert_eq!(bus.read(0x2400, &mut cart), 2);
        assert_eq!(bus.read(0x2800, &mut cart), 3);
        assert_eq!(bus.read(0x2C00, &mut cart), 4);
        assert_eq!(bus.mirroring(), Mirroring::FourScreen);
    }

    #[test]
    fn upper_nametable_mirror() {
        // $3000-$3EFF 镜像 $2000-$2EFF。
        let mut bus = PpuBus::new(Mirroring::Vertical);
        let mut cart = make_cart();
        bus.write(0x2500, 0x77, &mut cart);
        assert_eq!(bus.read(0x3500, &mut cart), 0x77);
        bus.write(0x3EFF, 0x88, &mut cart);
        assert_eq!(bus.read(0x2EFF, &mut cart), 0x88);
    }

    #[test]
    fn palette_mirror_hack() {
        // $3F10/$3F14/$3F18/$3F1C 镜像到 $3F00/$3F04/$3F08/$3F0C。
        let mut bus = PpuBus::new(Mirroring::Horizontal);
        let mut cart = make_cart();
        bus.write(0x3F10, 0x1A, &mut cart);
        assert_eq!(bus.read(0x3F00, &mut cart), 0x1A);
        bus.write(0x3F1C, 0x1B, &mut cart);
        assert_eq!(bus.read(0x3F0C, &mut cart), 0x1B);
        // $3F04/$3F08 为独立存储，不镜像 $3F00 系。
        bus.write(0x3F04, 0x2A, &mut cart);
        assert_eq!(bus.read(0x3F00, &mut cart), 0x1A);
        assert_eq!(bus.read(0x3F04, &mut cart), 0x2A);
        // $3F20-$3FFF 镜像 32 字节 palette。
        bus.write(0x3F21, 0x3C, &mut cart);
        assert_eq!(bus.read(0x3F01, &mut cart), 0x3C);
        bus.write(0x3F3F, 0x4D, &mut cart);
        assert_eq!(bus.read(0x3FFF, &mut cart), 0x4D);
    }

    #[test]
    fn chr_forward_to_mapper() {
        // $0000-$1FFF 转发 mapper 的 CHR ROM。
        let mut bus = PpuBus::new(Mirroring::Horizontal);
        let mut cart = make_cart();
        assert_eq!(bus.read(0x0106, &mut cart), 0x55);
        // CHR ROM 只读：写被忽略。
        bus.write(0x0106, 0xEE, &mut cart);
        assert_eq!(bus.read(0x0106, &mut cart), 0x55);
    }
}
