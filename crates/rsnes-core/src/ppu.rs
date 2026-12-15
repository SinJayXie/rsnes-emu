//! 逐像素 2C02 PPU：262×341 帧结构、背景/精灵流水线、v/t/fine_x 滚动、
//! 调色板合成（灰度/强调位）、精灵 0 命中、帧缓冲输出。
//!
//! 实现说明：
//! - 单周期步进 `clock()`，由上层按 CPU:PPU = 1:3 驱动。
//! - 背景采用 4 个 16 位移位寄存器（olc2C02 风格）：每 8 周期把新瓦片打入低 8 位，
//!   输出取 bit(15 - fine_x)；属性寄存器用 0x00/0xFF 字节展开平铺，免每瓦片重载。
//!   相比 8 位寄存器 + 锁存，16 位方案一次移位即可同时输出相邻瓦片数据，分支更少。
//! - 精灵评估在 cycle 257 一次性完成（行为与逐周期等价），258-320 每 8 周期取一个
//!   精灵图案；可见期用 dx = px - x 直接判定而非 X 计数器递减（结果等价）。
//! - 溢出 bug（m 读扫描跳变）为可选简化：此处直接扫满 64 项，第 9 个命中即置位。

use std::cell::RefCell;
use std::rc::Rc;

use crate::bus::PpuRegs;
use crate::mapper::{Cartridge, Mapper};
use crate::ppu_bus::PpuBus;

/// NES NTSC 2C02 标准 64 色 RGB 表（公认基准值，索引即调色板值）。
const NES_PALETTE: [[u8; 3]; 64] = [
    [84, 84, 84], [0, 30, 116], [8, 16, 144], [48, 0, 136], [68, 0, 100], [92, 0, 48], [84, 4, 0], [60, 24, 0],
    [32, 42, 0], [8, 58, 0], [0, 64, 0], [0, 60, 0], [0, 50, 60], [0, 0, 0], [0, 0, 0], [0, 0, 0],
    [152, 150, 152], [8, 76, 196], [48, 50, 236], [92, 30, 228], [136, 20, 176], [160, 20, 100], [152, 34, 32], [120, 60, 0],
    [84, 90, 0], [40, 114, 0], [8, 124, 0], [0, 118, 40], [0, 102, 120], [0, 0, 0], [0, 0, 0], [0, 0, 0],
    [236, 238, 236], [76, 154, 236], [120, 124, 236], [176, 98, 236], [228, 84, 236], [236, 88, 180], [236, 106, 100], [212, 136, 32],
    [160, 170, 0], [116, 196, 0], [76, 208, 32], [56, 204, 108], [56, 180, 204], [60, 60, 60], [0, 0, 0], [0, 0, 0],
    [236, 238, 236], [168, 204, 236], [188, 188, 236], [212, 178, 236], [236, 174, 236], [236, 174, 212], [236, 180, 176], [228, 196, 144],
    [204, 210, 120], [180, 222, 120], [168, 226, 144], [152, 226, 180], [160, 214, 228], [160, 162, 160], [0, 0, 0], [0, 0, 0],
];

/// 强调位近似合成：开启的通道衰减、其余增强（BGR 三位独立作用）。
fn emphasize(rgb: [u8; 3], e: u8) -> [u8; 3] {
    let mut c = [rgb[0] as u16, rgb[1] as u16, rgb[2] as u16]; // R,G,B
    // $2001 bit5=R(bit0)、bit6=G(bit1)、bit7=B(bit2)。
    if e & 1 != 0 { c[0] = c[0] * 27 / 32; c[1] = c[1] * 43 / 32; c[2] = c[2] * 43 / 32; }
    if e & 2 != 0 { c[1] = c[1] * 27 / 32; c[0] = c[0] * 43 / 32; c[2] = c[2] * 43 / 32; }
    if e & 4 != 0 { c[2] = c[2] * 27 / 32; c[0] = c[0] * 43 / 32; c[1] = c[1] * 43 / 32; }
    [c[0].min(255) as u8, c[1].min(255) as u8, c[2].min(255) as u8]
}

/// 逐像素 PPU。与 CPU 总线共享卡带（$2007 经 PpuBus 访问 CHR/VRAM 需要 `&mut Cartridge`）。
pub struct Ppu {
    cart: Rc<RefCell<Cartridge>>,
    bus: PpuBus,

    // $2000-$2007 寄存器状态
    ctrl: u8,        // $2000
    mask: u8,        // $2001
    vblank: bool,    // $2002 bit7
    sp0_hit: bool,   // $2002 bit6
    sp_overflow: bool, // $2002 bit5
    oam_addr: u8,    // $2003
    oam: [u8; 256],  // 主 OAM
    v: u16,          // loopy v（15 位）
    t: u16,          // loopy t
    fine_x: u8,      // fine X（3 位）
    w: bool,         // 写翻转
    read_buf: u8,    // $2007 读缓冲

    // 时序
    scanline: u16, // 0-261
    cycle: u16,    // 0-340
    odd_frame: bool,
    nmi_line: bool,     // 当前 NMI 电平 = vblank && nmi_enable
    nmi_edge: bool,     // 上升沿挂起（供 CPU 消费）

    // 背景流水线
    nt_latch: u8,
    at_latch: u8,
    bg_lo_latch: u8,
    bg_hi_latch: u8,
    bg_shift_lo: u16,
    bg_shift_hi: u16,
    attr_shift_lo: u16,
    attr_shift_hi: u16,

    // 精灵流水线（次 OAM：评估结果，输出于下一扫描线）
    sec: [[u8; 4]; 8],   // y, tile, attr, x
    sp0_in_sec: [bool; 8],
    sp_count: usize,
    sp_pat_lo: [u8; 8],
    sp_pat_hi: [u8; 8],
    sp_attr: [u8; 8],
    sp_x: [u8; 8],

    // 输出
    frame: [u8; 256 * 240 * 4],
    frame_ready: bool,
}

impl Ppu {
    /// 构造：镜像方式取自卡带配置。
    pub fn new(cart: Rc<RefCell<Cartridge>>) -> Self {
        let m = cart.borrow().mirroring();
        Ppu {
            cart,
            bus: PpuBus::new(m),
            ctrl: 0,
            mask: 0,
            vblank: false,
            sp0_hit: false,
            sp_overflow: false,
            oam_addr: 0,
            oam: [0; 256],
            v: 0,
            t: 0,
            fine_x: 0,
            w: false,
            read_buf: 0,
            scanline: 0,
            cycle: 0,
            odd_frame: false,
            nmi_line: false,
            nmi_edge: false,
            nt_latch: 0,
            at_latch: 0,
            bg_lo_latch: 0,
            bg_hi_latch: 0,
            bg_shift_lo: 0,
            bg_shift_hi: 0,
            attr_shift_lo: 0,
            attr_shift_hi: 0,
            sec: [[0; 4]; 8],
            sp0_in_sec: [false; 8],
            sp_count: 0,
            sp_pat_lo: [0; 8],
            sp_pat_hi: [0; 8],
            sp_attr: [0; 8],
            sp_x: [0; 8],
            frame: [0; 256 * 240 * 4],
            frame_ready: false,
        }
    }

    /// 复位到帧首（寄存器清零，VBlank/NMI 撤销）。
    pub fn reset(&mut self) {
        self.ctrl = 0;
        self.mask = 0;
        self.vblank = false;
        self.sp0_hit = false;
        self.sp_overflow = false;
        self.oam_addr = 0;
        self.v = 0;
        self.t = 0;
        self.fine_x = 0;
        self.w = false;
        self.read_buf = 0;
        self.scanline = 0;
        self.cycle = 0;
        self.odd_frame = false;
        self.nmi_line = false;
        self.nmi_edge = false;
        self.sp_count = 0;
        self.frame_ready = false;
    }

    /// 渲染使能 = 背景或精灵任一开启（$2001 bit3/bit4）。
    fn rendering_enabled(&self) -> bool {
        self.mask & 0x18 != 0
    }

    /// PPU 总线读（经 PpuBus，palette/hack 已在其中）。
    fn ppu_read(&mut self, addr: u16) -> u8 {
        self.bus.read(addr, &mut self.cart.borrow_mut())
    }

    /// PPU 总线写。
    fn ppu_write(&mut self, addr: u16, val: u8) {
        self.bus.write(addr, val, &mut self.cart.borrow_mut());
    }

    /// NMI 线电平：置位条件 = VBlank 标志 && $2000 bit7。
    fn update_nmi(&mut self) {
        let line = self.vblank && self.ctrl & 0x80 != 0;
        if line && !self.nmi_line {
            self.nmi_edge = true; // 记录上升沿
        }
        self.nmi_line = line;
    }

    /// NMI 线当前电平。
    pub fn nmi_line(&self) -> bool {
        self.nmi_line
    }

    /// 调试：palette RAM 快照。
    pub fn dbg_palette(&self) -> [u8; 32] {
        self.bus.dbg_palette()
    }

    /// 序列化 PPU 状态（寄存器 / loopy / OAM / 流水线 / VRAM / palette / 时序）。
    /// 帧缓冲（~246KB）不存档：读档后至多一帧内重新渲染完整画面。
    pub fn save_state(&mut self, w: &mut crate::savestate::StateWriter) {
        w.write_u8(self.ctrl);
        w.write_u8(self.mask);
        w.write_bool(self.vblank);
        w.write_bool(self.sp0_hit);
        w.write_bool(self.sp_overflow);
        w.write_u8(self.oam_addr);
        w.write_array(&self.oam);
        w.write_u16(self.v);
        w.write_u16(self.t);
        w.write_u8(self.fine_x);
        w.write_bool(self.w);
        w.write_u8(self.read_buf);
        w.write_u16(self.scanline);
        w.write_u16(self.cycle);
        w.write_bool(self.odd_frame);
        w.write_bool(self.nmi_line);
        w.write_bool(self.nmi_edge);
        w.write_u8(self.nt_latch);
        w.write_u8(self.at_latch);
        w.write_u8(self.bg_lo_latch);
        w.write_u8(self.bg_hi_latch);
        w.write_u16(self.bg_shift_lo);
        w.write_u16(self.bg_shift_hi);
        w.write_u16(self.attr_shift_lo);
        w.write_u16(self.attr_shift_hi);
        for s in &self.sec {
            w.write_array(s);
        }
        for &b in &self.sp0_in_sec {
            w.write_bool(b);
        }
        w.write_u8(self.sp_count as u8);
        w.write_array(&self.sp_pat_lo);
        w.write_array(&self.sp_pat_hi);
        w.write_array(&self.sp_attr);
        w.write_array(&self.sp_x);
        self.bus.save_state(w);
    }

    /// 从存档恢复 PPU 状态。失败时不修改任何字段。
    pub fn load_state(&mut self, r: &mut crate::savestate::StateReader) -> Result<(), crate::savestate::StateError> {
        // 先全部读入临时变量，最后统一赋值（保证失败不破坏现场）。
        let ctrl = r.read_u8()?;
        let mask = r.read_u8()?;
        let vblank = r.read_bool()?;
        let sp0_hit = r.read_bool()?;
        let sp_overflow = r.read_bool()?;
        let oam_addr = r.read_u8()?;
        let oam = r.read_array::<256>()?;
        let v = r.read_u16()?;
        let t = r.read_u16()?;
        let fine_x = r.read_u8()?;
        let wflag = r.read_bool()?;
        let read_buf = r.read_u8()?;
        let scanline = r.read_u16()?;
        let cycle = r.read_u16()?;
        let odd_frame = r.read_bool()?;
        let nmi_line = r.read_bool()?;
        let nmi_edge = r.read_bool()?;
        let nt_latch = r.read_u8()?;
        let at_latch = r.read_u8()?;
        let bg_lo_latch = r.read_u8()?;
        let bg_hi_latch = r.read_u8()?;
        let bg_shift_lo = r.read_u16()?;
        let bg_shift_hi = r.read_u16()?;
        let attr_shift_lo = r.read_u16()?;
        let attr_shift_hi = r.read_u16()?;
        let mut sec = [[0u8; 4]; 8];
        for s in &mut sec {
            *s = r.read_array::<4>()?;
        }
        let mut sp0_in_sec = [false; 8];
        for b in &mut sp0_in_sec {
            *b = r.read_bool()?;
        }
        let sp_count = r.read_u8()? as usize;
        let sp_pat_lo = r.read_array::<8>()?;
        let sp_pat_hi = r.read_array::<8>()?;
        let sp_attr = r.read_array::<8>()?;
        let sp_x = r.read_array::<8>()?;
        self.bus.load_state(r)?;
        if sp_count > 8 {
            return Err(crate::savestate::StateError(format!("精灵数越界: {sp_count}")));
        }
        self.ctrl = ctrl;
        self.mask = mask;
        self.vblank = vblank;
        self.sp0_hit = sp0_hit;
        self.sp_overflow = sp_overflow;
        self.oam_addr = oam_addr;
        self.oam = oam;
        self.v = v;
        self.t = t;
        self.fine_x = fine_x;
        self.w = wflag;
        self.read_buf = read_buf;
        self.scanline = scanline;
        self.cycle = cycle;
        self.odd_frame = odd_frame;
        self.nmi_line = nmi_line;
        self.nmi_edge = nmi_edge;
        self.nt_latch = nt_latch;
        self.at_latch = at_latch;
        self.bg_lo_latch = bg_lo_latch;
        self.bg_hi_latch = bg_hi_latch;
        self.bg_shift_lo = bg_shift_lo;
        self.bg_shift_hi = bg_shift_hi;
        self.attr_shift_lo = attr_shift_lo;
        self.attr_shift_hi = attr_shift_hi;
        self.sec = sec;
        self.sp0_in_sec = sp0_in_sec;
        self.sp_count = sp_count;
        self.sp_pat_lo = sp_pat_lo;
        self.sp_pat_hi = sp_pat_hi;
        self.sp_attr = sp_attr;
        self.sp_x = sp_x;
        Ok(())
    }

    /// 取走 NMI 上升沿（有未消费的边沿返回 true 并清除）。
    pub fn take_nmi(&mut self) -> bool {
        std::mem::take(&mut self.nmi_edge)
    }

    /// 上一帧是否已完整输出（进入 VBlank 时置位）。
    pub fn frame_complete(&self) -> bool {
        self.frame_ready
    }

    /// 取走帧缓冲（RGBA8，256×240），并清除完成标志。
    pub fn take_frame_buffer(&mut self) -> [u8; 256 * 240 * 4] {
        self.frame_ready = false;
        self.frame
    }

    /// 只读借用帧缓冲（调试用）。
    pub fn frame_buffer(&self) -> &[u8] {
        &self.frame
    }

    /// inc hori：取指完一瓦片后 X 坐标 +1（跨 31 触发 NT 横向切换）。
    fn inc_hori(&mut self) {
        if self.v & 0x001F == 31 {
            self.v &= !0x001F;
            self.v ^= 0x0400;
        } else {
            self.v += 1;
        }
    }

    /// inc vert：一行瓦片取完（cycle 256）Y +1（29 换屏、31 回 0）。
    fn inc_vert(&mut self) {
        if self.v & 0x7000 != 0x7000 {
            self.v += 0x1000;
        } else {
            self.v &= !0x7000;
            let mut y = (self.v & 0x03E0) >> 5;
            if y == 29 {
                y = 0;
                self.v ^= 0x0800;
            } else if y == 31 {
                y = 0;
            } else {
                y += 1;
            }
            self.v = (self.v & !0x03E0) | (y << 5);
        }
    }

    /// 把锁存的瓦片数据打入移位寄存器低 8 位（属性做 0x00/0xFF 平铺展开）。
    fn load_bg_shifters(&mut self) {
        self.bg_shift_lo = (self.bg_shift_lo & 0xFF00) | self.bg_lo_latch as u16;
        self.bg_shift_hi = (self.bg_shift_hi & 0xFF00) | self.bg_hi_latch as u16;
        self.attr_shift_lo = (self.attr_shift_lo & 0xFF00) | if self.at_latch & 1 != 0 { 0xFF } else { 0x00 };
        self.attr_shift_hi = (self.attr_shift_hi & 0xFF00) | if self.at_latch & 2 != 0 { 0xFF } else { 0x00 };
    }

    /// 四个移位寄存器整体左移一位（输出位固定看 bit15-fine_x）。
    fn shift_bg(&mut self) {
        self.bg_shift_lo <<= 1;
        self.bg_shift_hi <<= 1;
        self.attr_shift_lo <<= 1;
        self.attr_shift_hi <<= 1;
    }

    /// 背景取指：8 周期一循环 NT/AT/低/高（cycle 1-256、321-336）。
    fn bg_fetch(&mut self, phase: u16) {
        match phase {
            0 => {
                self.load_bg_shifters();
                self.nt_latch = self.ppu_read(0x2000 | (self.v & 0x0FFF));
            }
            2 => {
                let addr = 0x23C0 | (self.v & 0x0C00) | ((self.v >> 4) & 0x38) | ((self.v >> 2) & 0x07);
                let at = self.ppu_read(addr);
                // 瓦片在属性字节内的象限位移。
                let shift = ((self.v >> 4) & 4) | (self.v & 2);
                self.at_latch = (at >> shift) & 3;
            }
            4 => {
                let table = ((self.ctrl & 0x10) as u16) << 8; // 背景图案表 $0000/$1000
                let fine_y = (self.v >> 12) & 7;
                let addr = table | (self.nt_latch as u16) << 4 | fine_y;
                self.bg_lo_latch = self.ppu_read(addr);
            }
            6 => {
                let table = ((self.ctrl & 0x10) as u16) << 8;
                let fine_y = (self.v >> 12) & 7;
                let addr = table | (self.nt_latch as u16) << 4 | fine_y;
                self.bg_hi_latch = self.ppu_read(addr + 8);
            }
            7 => self.inc_hori(),
            _ => {}
        }
    }

    /// 精灵评估（cycle 257）：扫主 OAM，Y 匹配下一扫描线的精灵进次 OAM（最多 8）。
    /// 溢出简化：不做 m 读扫描错误 bug，第 9 个命中直接置位并停止。
    fn eval_sprites(&mut self) {
        self.sp_count = 0;
        self.sp0_in_sec = [false; 8];
        let h = if self.ctrl & 0x20 != 0 { 16 } else { 8 };
        // 评估的是 scanline+1 的显示行（跨帧取模）。
        let next = ((self.scanline as i32 + 1) % 262) as i32;
        for n in 0..64u16 {
            let y = self.oam[(n * 4) as usize] as i32;
            let row = ((next - y) % 262 + 262) % 262;
            if row < h {
                if self.sp_count == 8 {
                    self.sp_overflow = true;
                    return;
                }
                let i = (n * 4) as usize;
                self.sec[self.sp_count] = [self.oam[i], self.oam[i + 1], self.oam[i + 2], self.oam[i + 3]];
                self.sp0_in_sec[self.sp_count] = n == 0;
                self.sp_count += 1;
            }
        }
    }

    /// 精灵图案取指（cycle 258-320，每 8 周期一个槽位）。
    fn fetch_sprite_pattern(&mut self, slot: usize) {
        if slot >= self.sp_count {
            return; // 空槽位保持透明（pattern=0），无需清理
        }
        let [y, tile, attr, x] = self.sec[slot];
        let h = if self.ctrl & 0x20 != 0 { 16 } else { 8 };
        let next = ((self.scanline as i32 + 1) % 262) as i32;
        let row = ((next - y as i32) % 262 + 262) % 262;
        let flip_v = attr & 0x80 != 0;
        let row_eff = if flip_v { h as i32 - 1 - row } else { row } as u16;
        let (tile, row_in, table) = if h == 8 {
            (tile as u16, row_eff, ((self.ctrl & 0x08) as u16) * 0x1000)
        } else {
            // 8x16：bank 由 tile bit0 选（翻转后行同样决定半tile）。
            let table = (tile as u16 & 1) * 0x1000;
            let tile = (tile & 0xFE) as u16 + (row_eff >> 3);
            (tile, row_eff & 7, table)
        };
        let addr = table | tile << 4 | row_in;
        let mut lo = self.ppu_read(addr);
        let mut hi = self.ppu_read(addr + 8);
        if attr & 0x40 != 0 {
            // 水平翻转：位序反转后统一取 bit(7-col)。
            lo = lo.reverse_bits();
            hi = hi.reverse_bits();
        }
        self.sp_pat_lo[slot] = lo;
        self.sp_pat_hi[slot] = hi;
        self.sp_attr[slot] = attr;
        self.sp_x[slot] = x;
    }

    /// 可见像素合成（cycle 1-256）：背景 + 精灵仲裁、裁剪、灰度/强调、写帧缓冲。
    fn render_pixel(&mut self) {
        let px = (self.cycle - 1) as usize; // 0-255
        let m = self.mask;

        // 背景像素（低 2 位图案 + 高 2 位属性）。图案位 00 = 透明，
        // 一律显示 backdrop（$3F00），与属性调色板无关（硬件行为）。
        let mut bg_pix = 0u8;
        if m & 0x08 != 0 && !(px < 8 && m & 0x02 == 0) {
            let bit = 0x8000u16 >> self.fine_x;
            let p0 = (self.bg_shift_lo & bit != 0) as u8;
            let p1 = (self.bg_shift_hi & bit != 0) as u8;
            let pix2 = p1 << 1 | p0;
            if pix2 != 0 {
                let a0 = (self.attr_shift_lo & bit != 0) as u8;
                let a1 = (self.attr_shift_hi & bit != 0) as u8;
                bg_pix = a1 << 3 | a0 << 2 | pix2;
            }
        }

        // 精灵像素：低 index 优先；同时单独检测精灵 0 命中。
        let mut sp_pix = 0u8;
        let mut sp_attr_sel = 0u8;
        let mut sp_front = false;
        let mut hit = false;
        if m & 0x10 != 0 && !(px < 8 && m & 0x04 == 0) {
            for i in 0..self.sp_count {
                let dx = px as i16 - self.sp_x[i] as i16;
                if !(0..8).contains(&dx) {
                    continue;
                }
                let b = 7 - dx as u8; // 水平翻转已在取指时 reverse_bits
                let p = (self.sp_pat_lo[i] >> b & 1) | (self.sp_pat_hi[i] >> b & 1) << 1;
                if p == 0 {
                    continue;
                }
                sp_pix = p;
                sp_attr_sel = self.sp_attr[i];
                sp_front = self.sp_attr[i] & 0x20 == 0;
                // 精灵 0 命中：双方非透明、非最右列、渲染全开、
                // 左 8 像素需两路裁剪都关闭（px>=8 或 mask bit1/bit2 同开）。
                if self.sp0_in_sec[i] && bg_pix != 0 && px != 255 && (px >= 8 || m & 0x06 == 0) {
                    hit = true;
                }
                break;
            }
        }
        if hit {
            self.sp0_hit = true;
        }

        // 调色板查找与合成。
        let idx = if sp_pix != 0 && (sp_front || bg_pix == 0) {
            0x3F10 | ((sp_attr_sel & 3) as u16) << 2 | sp_pix as u16
        } else if bg_pix != 0 {
            0x3F00 | bg_pix as u16
        } else {
            0x3F00
        };
        let mut color = self.ppu_read(idx);
        if m & 0x01 != 0 {
            color &= 0x30; // 灰度
        }
        let rgb = emphasize(NES_PALETTE[(color & 0x3F) as usize], (m >> 5) & 7);
        let off = (self.scanline as usize * 256 + px) * 4;
        self.frame[off] = rgb[0];
        self.frame[off + 1] = rgb[1];
        self.frame[off + 2] = rgb[2];
        self.frame[off + 3] = 0xFF;
    }

    /// 渲染禁用时的输出：背景色 hack——v 指向 $3F00-$3FFF 时直接读该 palette 项。
    fn render_pixel_bg_off(&mut self) {
        let px = (self.cycle - 1) as usize;
        let m = self.mask;
        let mut color = if self.v & 0x3F00 == 0x3F00 {
            self.ppu_read(0x3F00 | (self.v & 0x1F))
        } else {
            self.ppu_read(0x3F00)
        };
        if m & 0x01 != 0 {
            color &= 0x30;
        }
        let rgb = emphasize(NES_PALETTE[(color & 0x3F) as usize], (m >> 5) & 7);
        let off = (self.scanline as usize * 256 + px) * 4;
        self.frame[off] = rgb[0];
        self.frame[off + 1] = rgb[1];
        self.frame[off + 2] = rgb[2];
        self.frame[off + 3] = 0xFF;
    }

    /// 单 PPU 周期步进（上层按 CPU:PPU = 1:3 调用）。
    pub fn clock(&mut self) {
        // 奇数帧在渲染使能时跳过 pre-render 的 (0,0) 空闲周期。
        if self.scanline == 261 && self.cycle == 0 && self.odd_frame && self.rendering_enabled() {
            self.cycle = 1;
        }
        let sl = self.scanline;
        let cy = self.cycle;
        let visible = sl <= 239;
        let prerender = sl == 261;

        if visible || prerender {
            // pre-render cycle 1：清 VBlank / 精灵 0 / 溢出标志。
            if prerender && cy == 1 {
                self.vblank = false;
                self.sp0_hit = false;
                self.sp_overflow = false;
                self.update_nmi();
            }
            if self.rendering_enabled() {
                // 背景移位 + 取指（cycle 2-257、321-337）。
                if (2..258).contains(&cy) || (321..338).contains(&cy) {
                    self.shift_bg();
                    self.bg_fetch((cy - 1) % 8);
                }
                if cy == 256 {
                    self.inc_vert();
                }
                // 水平位拷贝（每线 cycle 257）。
                if cy == 257 {
                    self.v = (self.v & 0x7BE0) | (self.t & 0x041F);
                }
                // 垂直位拷贝（pre-render 280-304）。
                if prerender && (280..=304).contains(&cy) {
                    self.v = (self.v & 0x041F) | (self.t & 0x7BE0);
                }
                // 精灵评估 + 图案取指（257-320）。
                if cy == 257 {
                    self.eval_sprites();
                }
                if (258..=320).contains(&cy) && (cy - 258) % 8 == 0 {
                    self.fetch_sprite_pattern((cy - 258) as usize / 8);
                }
                // 像素输出（可见扫描线）。
                if visible && (1..=256).contains(&cy) {
                    self.render_pixel();
                }
            } else if visible && (1..=256).contains(&cy) {
                self.render_pixel_bg_off();
            }
        }

        // VBlank 置位（scanline 241 cycle 1）。
        if sl == 241 && cy == 1 {
            self.vblank = true;
            self.update_nmi();
            self.frame_ready = true; // 一帧画面完成
        }

        // 推进 341×262。
        self.cycle += 1;
        if self.cycle >= 341 {
            self.cycle = 0;
            self.scanline += 1;
            if self.scanline >= 262 {
                self.scanline = 0;
                self.odd_frame = !self.odd_frame;
            }
        }
    }

    /// $2007 读：nametable 区走缓冲，palette 直接读并把 nametable 镜像装入缓冲；随后 v 增量。
    fn vram_data_read(&mut self) -> u8 {
        let addr = self.v & 0x3FFF;
        let val = if addr >= 0x3F00 {
            let v = self.ppu_read(addr);
            self.read_buf = self.ppu_read(addr & 0x2FFF); // 缓冲回 nametable 镜像
            v
        } else {
            let out = self.read_buf;
            self.read_buf = self.ppu_read(addr);
            out
        };
        self.v = self.v.wrapping_add(if self.ctrl & 0x04 != 0 { 32 } else { 1 });
        val
    }

    /// $2007 写：经 PpuBus 写入后 v 增量。
    fn vram_data_write(&mut self, val: u8) {
        self.ppu_write(self.v & 0x3FFF, val);
        self.v = self.v.wrapping_add(if self.ctrl & 0x04 != 0 { 32 } else { 1 });
    }

    /// 寄存器读（reg 已折叠为 0-7）。
    pub fn reg_read(&mut self, reg: u16) -> u8 {
        match reg & 7 {
            0 => self.ctrl,
            1 => self.mask,
            2 => {
                let val = self.status_bits() | (self.read_buf & 0x1F); // 低 5 位开放总线残留
                self.vblank = false; // 读清 VBlank + 写翻转复位
                self.w = false;
                self.update_nmi();
                val
            }
            3 => self.oam_addr,
            // 可见期读有硬件 glitch，简化为直接返回 OAM 字节。
            4 => self.oam[self.oam_addr as usize],
            5 | 6 => 0, // 写寄存器，读为开放总线残留（简化 0）
            7 => self.vram_data_read(),
            _ => unreachable!(),
        }
    }

    /// 寄存器写。
    pub fn reg_write(&mut self, reg: u16, val: u8) {
        match reg & 7 {
            0 => {
                self.ctrl = val;
                self.t = (self.t & 0x73FF) | ((val & 0x03) as u16) << 10; // nametable 选择
                self.update_nmi(); // NMI 使能写入时 VBlank 已置位则立即拉线
            }
            1 => self.mask = val,
            2 => {} // 状态只读
            3 => self.oam_addr = val,
            4 => {
                self.oam[self.oam_addr as usize] = val;
                self.oam_addr = self.oam_addr.wrapping_add(1);
            }
            5 => {
                if !self.w {
                    // 第一次写：X（fine_x 3 位 + 粗 X 5 位进 t 低 5 位）。
                    self.fine_x = val & 7;
                    self.t = (self.t & 0x7FE0) | (val >> 3) as u16;
                } else {
                    // 第二次写：Y（fine Y 3 位进 v 高 3 位，粗 Y 5 位进 bit5-9）。
                    self.t = (self.t & 0x0C1F)
                        | ((val & 7) as u16) << 12
                        | ((val & 0xF8) as u16) << 2;
                }
                self.w = !self.w;
            }
            6 => {
                if !self.w {
                    self.t = (self.t & 0x00FF) | ((val & 0x3F) as u16) << 8;
                } else {
                    self.t = (self.t & 0x7F00) | val as u16;
                    self.v = self.t; // 第二次写完成即拷贝到 v
                }
                self.w = !self.w;
            }
            7 => self.vram_data_write(val),
            _ => unreachable!(),
        }
    }

    /// 组装 $2002 状态位。
    fn status_bits(&self) -> u8 {
        (self.vblank as u8) << 7 | (self.sp0_hit as u8) << 6 | (self.sp_overflow as u8) << 5
    }
}

impl PpuRegs for Ppu {
    fn reg_read(&mut self, reg: u16) -> u8 {
        Ppu::reg_read(self, reg)
    }
    fn reg_write(&mut self, reg: u16, val: u8) {
        Ppu::reg_write(self, reg, val)
    }
    fn save_state(&mut self, w: &mut crate::savestate::StateWriter) {
        Ppu::save_state(self, w);
    }
    fn load_state(&mut self, r: &mut crate::savestate::StateReader) -> Result<(), crate::savestate::StateError> {
        Ppu::load_state(self, r)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// NROM 卡带：2x16K PRG + chr_banks 个 8K CHR（fill 填充）。
    fn make_cart(chr_banks: u8, flags6: u8, fill: u8) -> Cartridge {
        let mut rom = vec![0x4E, 0x45, 0x53, 0x1A, 2, chr_banks, flags6, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        rom.resize(16 + 32768 + chr_banks as usize * 8192, fill);
        Cartridge::from_rom(crate::cartridge::parse_ines(&rom).unwrap()).unwrap()
    }

    fn make_ppu(chr_banks: u8, flags6: u8, fill: u8) -> Ppu {
        Ppu::new(Rc::new(RefCell::new(make_cart(chr_banks, flags6, fill))))
    }

    /// 推进到指定 (scanline, cycle)。
    fn run_until(p: &mut Ppu, sl: u16, cy: u16) {
        let mut guard = 0;
        while (p.scanline, p.cycle) != (sl, cy) {
            p.clock();
            guard += 1;
            assert!(guard < 262 * 341 * 3, "run_until 超时");
        }
    }

    #[test]
    fn loopy_2005_writes() {
        let mut p = make_ppu(1, 0, 0);
        // $2005 第一次写 X=0x55：fine_x=5，t 粗 X=0x55>>3=0x0A。
        p.reg_write(5, 0x55);
        assert_eq!(p.fine_x, 5);
        assert_eq!(p.t & 0x001F, 0x0A);
        assert!(p.w);
        // 第二次写 Y=0xAA：fine_y=2，粗 Y=0xAA>>3=0x15。
        p.reg_write(5, 0xAA);
        assert_eq!(p.t >> 12 & 7, 2);
        assert_eq!(p.t >> 5 & 0x1F, 0x15);
        assert!(!p.w);
    }

    #[test]
    fn loopy_2006_writes() {
        let mut p = make_ppu(1, 0, 0);
        // $2006 两次写 $2345 → v == t == 0x2345。
        p.reg_write(6, 0x23);
        assert_eq!(p.t, 0x2300);
        assert!(p.w);
        p.reg_write(6, 0x45);
        assert_eq!(p.t, 0x2345);
        assert_eq!(p.v, 0x2345);
        assert!(!p.w);
        // $2000 写入设置 t 的 nametable 位。
        p.reg_write(0, 0x02); // NT=2 → bit11
        assert_eq!(p.t & 0x0C00, 0x0800);
    }

    #[test]
    fn vram_read_buffer_and_increment() {
        let mut p = make_ppu(1, 0, 0);
        // 增量 1：写 $2000=0x11、$2001=0x22。
        p.reg_write(6, 0x20);
        p.reg_write(6, 0x00);
        p.reg_write(7, 0x11);
        p.reg_write(7, 0x22);
        assert_eq!(p.v, 0x2002);
        // 重定位后首次读返回旧缓冲，第二次读到 0x11。
        p.reg_write(6, 0x20);
        p.reg_write(6, 0x00);
        assert_eq!(p.reg_read(7), 0x00); // 旧缓冲
        assert_eq!(p.v, 0x2001);
        assert_eq!(p.reg_read(7), 0x11);
        assert_eq!(p.reg_read(7), 0x22);
        assert_eq!(p.v, 0x2003);
        // 增量 32：$2000 bit2。
        p.reg_write(0, 0x04);
        p.reg_write(6, 0x20);
        p.reg_write(6, 0x40);
        p.reg_write(7, 0x77); // v→0x2060
        p.reg_write(6, 0x20);
        p.reg_write(6, 0x40);
        assert_eq!(p.reg_read(7), 0x00); // 旧缓冲
        assert_eq!(p.reg_read(7), 0x77);
        assert_eq!(p.v, 0x2080); // 0x2040 + 32 + 32
    }

    #[test]
    fn vblank_and_nmi_edge() {
        let mut p = make_ppu(1, 0, 0);
        p.reg_write(0, 0x80); // NMI 使能
        run_until(&mut p, 241, 2); // cycle 1 的时钟置位 VBlank，停到 2 观察
        assert!(p.nmi_line()); // NMI 线拉高（须在读 $2002 前，读会清 VBlank）
        assert!(p.take_nmi()); // 上升沿
        assert!(!p.take_nmi()); // 边沿消费后清
        // 读 $2002：VBlank 置位且读后清除，NMI 线拉低。
        assert_eq!(p.reg_read(2) & 0x80, 0x80);
        assert!(!p.nmi_line());
        assert!(!p.w); // 写翻转复位
        // pre-render 清除：跑过 261 后 VBlank 应保持低直至下一帧 241。
        run_until(&mut p, 261, 2);
        assert_eq!(p.reg_read(2) & 0x80, 0x00);
        run_until(&mut p, 241, 2);
        assert_eq!(p.reg_read(2) & 0x80, 0x80);
        assert!(p.take_nmi());
        // NMI 关闭后线不拉高。
        p.reg_write(0, 0x00);
        assert!(!p.nmi_line());
    }

    #[test]
    fn nametable_mirroring_via_2007() {
        // 垂直镜像：$2800 与 $2000 同页。
        let mut p = make_ppu(1, 0x01, 0);
        p.reg_write(6, 0x20);
        p.reg_write(6, 0x00);
        p.reg_write(7, 0xAA);
        p.reg_write(6, 0x28);
        p.reg_write(6, 0x00);
        p.reg_read(7); // 丢弃旧缓冲
        assert_eq!(p.reg_read(7), 0xAA);
        // 水平镜像：$2400 与 $2000 同页。
        let mut p = make_ppu(1, 0x00, 0);
        p.reg_write(6, 0x20);
        p.reg_write(6, 0x00);
        p.reg_write(7, 0xBB);
        p.reg_write(6, 0x24);
        p.reg_write(6, 0x00);
        p.reg_read(7);
        assert_eq!(p.reg_read(7), 0xBB);
    }

    #[test]
    fn palette_mirror_hack_via_2007() {
        let mut p = make_ppu(1, 0, 0);
        p.reg_write(6, 0x3F);
        p.reg_write(6, 0x10); // $3F10 镜像 $3F00
        p.reg_write(7, 0x2A);
        p.reg_write(6, 0x3F);
        p.reg_write(6, 0x00);
        // palette 直接读（不走缓冲）。
        assert_eq!(p.reg_read(7), 0x2A);
        // $3F04 与 $3F08 独立。
        p.reg_write(6, 0x3F);
        p.reg_write(6, 0x04);
        p.reg_write(7, 0x2B);
        p.reg_write(6, 0x3F);
        p.reg_write(6, 0x08);
        assert_eq!(p.reg_read(7), 0x00);
        p.reg_write(6, 0x3F);
        p.reg_write(6, 0x04);
        assert_eq!(p.reg_read(7), 0x2B);
    }

    #[test]
    fn sprite_evaluation_8_limit_and_overflow() {
        let mut p = make_ppu(1, 0, 0);
        p.reg_write(1, 0x18); // 渲染使能（评估前提）
        // OAM：前 10 个精灵 Y=0，其余空。
        for n in 0..10u16 {
            p.reg_write(3, (n * 4) as u8);
            p.reg_write(4, 0); // Y
            p.reg_write(4, 1); // tile
            p.reg_write(4, 0); // attr
            p.reg_write(4, n as u8 * 10); // X
        }
        // pre-render (261) 的评估针对 scanline 0（row=0-y 匹配 Y=0）。
        run_until(&mut p, 261, 258);
        assert!(p.sp_overflow, "溢出标志应置位");
        assert_eq!(p.sp_count, 8, "次 OAM 只保留 8 个");
        assert!(p.sp0_in_sec[0], "sprite 0 在槽位 0");
    }

    #[test]
    fn sprite_zero_hit() {
        let mut p = make_ppu(1, 0, 0xFF); // CHR 全 1 → 图案全非透明
        // OAM：sprite0 Y=1 tile=1 attr=0 X=8。
        p.reg_write(3, 0);
        p.reg_write(4, 1);
        p.reg_write(4, 1);
        p.reg_write(4, 0);
        p.reg_write(4, 8);
        // 命名表 tile=1（非 0 → 背景非透明）。
        p.reg_write(6, 0x20);
        p.reg_write(6, 0x00);
        for _ in 0..32 {
            p.reg_write(7, 1);
        }
        // 全色 palette 任意，图案非 0 即可；开 bg+sp 渲染、左 8 显示。
        p.reg_write(1, 0x1E);
        // scanline 1 cycle 9 = 像素 x=8 处双方非透明。
        run_until(&mut p, 1, 10);
        assert_eq!(p.reg_read(2) & 0x40, 0x40, "精灵 0 命中应置位");
        // 未使能渲染则不命中。
        let mut p = make_ppu(1, 0, 0xFF);
        p.reg_write(3, 0);
        p.reg_write(4, 1);
        p.reg_write(4, 1);
        p.reg_write(4, 0);
        p.reg_write(4, 8);
        p.reg_write(6, 0x20);
        p.reg_write(6, 0x00);
        for _ in 0..32 {
            p.reg_write(7, 1);
        }
        p.reg_write(1, 0x00);
        run_until(&mut p, 1, 10);
        assert_eq!(p.reg_read(2) & 0x40, 0x00);
    }

    #[test]
    fn frame_timing_and_output() {
        let mut p = make_ppu(1, 0, 0);
        assert!(!p.frame_complete());
        run_until(&mut p, 241, 2);
        assert!(p.frame_complete()); // 进入 VBlank 即帧完成
        // 全零画面：帧缓冲 alpha 全 FF。
        let f = p.take_frame_buffer();
        assert!(!p.frame_complete());
        for i in 0..240usize {
            let off = (i * 256 + 100) * 4;
            assert_eq!(&f[off..off + 4], &[84, 84, 84, 0xFF]);
        }
        // 渲染禁用 + v 指向 palette 的背景色 hack。
        let mut p = make_ppu(1, 0, 0);
        p.reg_write(6, 0x3F);
        p.reg_write(6, 0x06); // $3F06
        p.reg_write(7, 0x16); // 红
        p.reg_write(6, 0x3F); // v=$3F06（渲染禁用下输出该色）
        p.reg_write(6, 0x06);
        run_until(&mut p, 0, 5);
        let f = p.take_frame_buffer();
        let off = (0 * 256 + 2) * 4;
        assert_eq!(&f[off..off + 3], &[152, 34, 32]); // NES_PALETTE[0x16]
    }

    #[test]
    fn horizontal_and_vertical_copy() {
        let mut p = make_ppu(1, 0, 0);
        p.reg_write(1, 0x08); // 渲染使能：取指会推进 v，用于验证拷贝还原
        p.reg_write(5, 0x2B); // fine_x=3, 粗X=5
        p.reg_write(5, 0x11); // fine_y=1, 粗Y=2
        let t = p.t;
        assert_eq!(t, 0x1000 | 0x0040 | 0x0005);
        // pre-render cycle 257 水平位拷贝：v 低 6 位 == t 低 6 位。
        run_until(&mut p, 261, 258);
        assert_eq!(p.v & 0x041F, t & 0x041F, "水平位已从 t 拷贝");
        // 280-304 垂直位拷贝：v 高位 == t 高位（此前 inc_vert 已改动 fine_y）。
        run_until(&mut p, 0, 1);
        assert_eq!(p.v & 0x7BE0, t & 0x7BE0, "垂直位已从 t 拷贝");
    }

    #[test]
    fn oam_2004_access() {
        let mut p = make_ppu(1, 0, 0);
        p.reg_write(3, 0x05);
        p.reg_write(4, 0x7C);
        p.reg_write(4, 0x11);
        assert_eq!(p.oam_addr, 0x07); // 每写 +1
        p.reg_write(3, 0x05);
        assert_eq!(p.reg_read(4), 0x7C);
    }

    #[test]
    fn odd_frame_skip() {
        // 渲染使能时 odd frame 的 pre-render (0,0) 跳过 1 周期（全帧 89342→89341）。
        let mut p = make_ppu(1, 0, 0);
        p.reg_write(1, 0x08);
        let mut n = 0;
        while !p.frame_complete() {
            p.clock();
            n += 1;
        }
        assert_eq!(n, 82183); // (0,0) → 置位 VBlank 的时钟（进入 (241,1)）
        p.take_frame_buffer();
        let mut n = 0;
        while !p.frame_complete() {
            p.clock();
            n += 1;
        }
        assert_eq!(n, 89342); // 此帧 odd 尚未翻转，无跳过
        p.take_frame_buffer();
        let mut n = 0;
        while !p.frame_complete() {
            p.clock();
            n += 1;
        }
        assert_eq!(n, 89341); // odd frame 跳过 1 周期
        // 渲染禁用后不再跳过。
        p.reg_write(1, 0x00);
        p.take_frame_buffer();
        let mut n = 0;
        while !p.frame_complete() {
            p.clock();
            n += 1;
        }
        assert_eq!(n, 89342);
    }
}
