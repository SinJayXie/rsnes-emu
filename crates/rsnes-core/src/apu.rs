//! 2A03 APU：双脉冲、三角、噪声、DMC 五声道 + 帧计数器 + 采样输出。
//!
//! 时钟模型：每 CPU 周期调用一次 [`Apu::clock_cycle`]（由 [`Nes`](crate::nes::Nes)
//! 的主循环经总线驱动）；帧计数器按 CPU 周期数推进，在 quarter/half 帧边界
//! 触发包络/线性计数/长度/扫频事件；输出侧用小数分频器把 1.79MHz 原生采样
//! 降采样到目标输出率（默认 44100Hz），与 FDS 声道线性混合、经单极低通后
//! 写入内部环形缓冲。
//!
//! 热路径约束：全部静态结构、无堆分配、无动态分发。

/// NTSC CPU 时钟频率。
pub const CPU_HZ: f64 = 1_789_772.5;

/// 环形缓冲容量（f32 样本数，2 的幂）。≈371ms @44.1kHz。
const RING_CAP: usize = 1 << 14;

/// 单声道输出环形缓冲（仅模拟线程读写，无需原子操作）。
pub struct SampleRing {
    buf: Box<[f32; RING_CAP]>,
    read: usize,
    write: usize,
}

impl SampleRing {
    fn new() -> Self {
        Self { buf: Box::new([0.0; RING_CAP]), read: 0, write: 0 }
    }
    fn len(&self) -> usize {
        self.write.wrapping_sub(self.read) & (RING_CAP - 1)
    }
    fn push(&mut self, s: f32) {
        let w = self.write & (RING_CAP - 1);
        self.buf[w] = s;
        self.write = self.write.wrapping_add(1);
        if self.len() == RING_CAP {
            self.read = self.read.wrapping_add(1); // 满：丢最旧
        }
    }
    /// 清空缓冲（reset 时调用）。
    fn clear(&mut self) {
        self.read = 0;
        self.write = 0;
    }
    /// 取出至多 out.len() 个样本，返回实际数量。
    pub fn take(&mut self, out: &mut [f32]) -> usize {
        let n = out.len().min(self.len());
        for o in out.iter_mut().take(n) {
            *o = self.buf[self.read & (RING_CAP - 1)];
            self.read = self.read.wrapping_add(1);
        }
        n
    }
}

/// 长度计数器加载表（NTSC）。
const LENGTH_TABLE: [u8; 32] = [
    10, 254, 20, 2, 40, 4, 80, 6, 160, 8, 60, 10, 14, 12, 26, 14, 12, 16, 24, 18, 48, 20, 96, 22,
    192, 24, 72, 26, 16, 28, 32, 30,
];

/// 噪声周期表（NTSC）。
const NOISE_PERIOD: [u16; 16] =
    [4, 8, 16, 32, 64, 96, 128, 256, 344, 456, 672, 944, 1082, 1370, 1662, 2136];

/// DMC 采样率表（NTSC，单位：CPU 周期/位）。
const DMC_RATE: [u16; 16] =
    [428, 380, 340, 320, 286, 254, 226, 214, 190, 160, 142, 128, 106, 84, 72, 54];

/// 占空比表（4 种 × 8 步）。
const DUTY: [[u8; 8]; 4] = [
    [0, 1, 0, 0, 0, 0, 0, 0],
    [0, 1, 1, 0, 0, 0, 0, 0],
    [0, 1, 1, 1, 1, 0, 0, 0],
    [1, 0, 0, 1, 1, 1, 1, 1],
];

/// 包络单元（脉冲/噪声共享逻辑）。
#[derive(Default)]
struct Envelope {
    volume: u8,
    constant: bool,
    loop_flag: bool,
    start: bool,
    divider: u8,
    decay: u8,
}

impl Envelope {
    fn quarter(&mut self) {
        if self.start {
            self.start = false;
            self.decay = 15;
            self.divider = self.volume + 1;
        } else if self.divider > 0 {
            self.divider -= 1;
        } else {
            self.decay = if self.loop_flag {
                15
            } else if self.decay > 0 {
                self.decay - 1
            } else {
                0
            };
            self.divider = self.volume + 1;
        }
    }
    fn out(&self) -> u8 {
        if self.constant { self.volume } else { self.decay }
    }
}

/// 长度计数器（使能判断在外层声道）。
#[derive(Default)]
struct LengthCounter {
    counter: u8,
    halt: bool,
}

impl LengthCounter {
    fn half(&mut self) {
        if !self.halt && self.counter > 0 {
            self.counter -= 1;
        }
    }
    fn load(&mut self, val: u8) {
        self.counter = LENGTH_TABLE[(val & 0x1F) as usize];
    }
}

/// 脉冲声道。`channel` 为 0/1（扫频负向的 ones' complement 微调用）。
struct Pulse {
    channel: u8,
    enabled: bool,
    duty: u8,
    duty_pos: u8,
    timer_reload: u16,
    timer: u16,
    env: Envelope,
    len: LengthCounter,
    sweep_enabled: bool,
    sweep_negate: bool,
    sweep_period: u8,
    sweep_divider: u8,
    sweep_reload: bool,
}

impl Pulse {
    fn new(channel: u8) -> Self {
        Self {
            channel,
            enabled: false,
            duty: 0,
            duty_pos: 0,
            timer_reload: 0,
            timer: 0,
            env: Envelope::default(),
            len: LengthCounter::default(),
            sweep_enabled: false,
            sweep_negate: false,
            sweep_period: 0,
            sweep_divider: 0,
            sweep_reload: false,
        }
    }

    /// 扫频目标周期。
    fn sweep_target(&self) -> u16 {
        let delta = self.timer_reload >> self.sweep_period;
        if self.sweep_negate {
            let t = self.timer_reload.wrapping_sub(delta);
            if self.channel == 1 { t.wrapping_sub(1) } else { t }
        } else {
            self.timer_reload.wrapping_add(delta)
        }
    }

    /// 扫频静音判定（周期 <8 或目标越界）。
    fn sweep_mute(&self) -> bool {
        self.timer_reload < 8 || if self.sweep_negate { self.sweep_target() > 0x800 } else { self.sweep_target() > 0x7FF }
    }

    /// half 帧事件：长度计数 + 扫频。
    fn half(&mut self) {
        self.len.half();
        if self.sweep_reload {
            self.sweep_divider = self.sweep_period + 1;
            self.sweep_reload = false;
        } else if self.sweep_divider > 0 {
            self.sweep_divider -= 1;
        } else {
            self.sweep_divider = self.sweep_period + 1;
            let mute = self.timer_reload < 8
                || if self.sweep_negate { self.sweep_target() > 0x800 } else { self.sweep_target() > 0x7FF };
            if self.sweep_enabled && self.sweep_period > 0 && !mute {
                self.timer_reload = self.sweep_target();
            }
        }
    }

    fn out(&self) -> u8 {
        if !self.enabled
            || self.len.counter == 0
            || self.sweep_mute()
            || DUTY[self.duty as usize][self.duty_pos as usize] == 0
        {
            0
        } else {
            self.env.out()
        }
    }
}

/// 三角波 32 步序列值。
fn tri_step(i: u8) -> u8 {
    if i < 16 { i } else { 31 - i }
}

/// 三角声道。
struct Triangle {
    enabled: bool,
    timer_reload: u16,
    timer: u16,
    duty_pos: u8,
    len: LengthCounter,
    linear: u8,
    linear_reload: u8,
    linear_start: bool,
    control: bool,
}

impl Triangle {
    fn new() -> Self {
        Self {
            enabled: false,
            timer_reload: 0,
            timer: 0,
            duty_pos: 0,
            len: LengthCounter::default(),
            linear: 0,
            linear_reload: 0,
            linear_start: false,
            control: false,
        }
    }
    fn quarter(&mut self) {
        if self.linear_start {
            self.linear = self.linear_reload;
        } else if self.linear > 0 {
            self.linear -= 1;
        }
        if !self.control {
            self.linear_start = false;
        }
    }
    fn out(&self) -> u8 {
        if self.enabled && self.len.counter > 0 {
            tri_step(self.duty_pos)
        } else {
            0
        }
    }
}

/// 噪声声道。
struct Noise {
    enabled: bool,
    timer_reload: u16,
    timer: u16,
    shift: u16,
    mode_short: bool,
    env: Envelope,
    len: LengthCounter,
}

impl Noise {
    fn new() -> Self {
        Self {
            enabled: false,
            timer_reload: NOISE_PERIOD[0],
            timer: 0,
            shift: 1,
            mode_short: false,
            env: Envelope::default(),
            len: LengthCounter::default(),
        }
    }
    fn out(&self) -> u8 {
        if self.enabled && self.len.counter > 0 && self.shift & 1 == 0 {
            self.env.out()
        } else {
            0
        }
    }
}

/// DMC 声道。样本内存读取由总线层代劳（每次窃取 4 CPU 周期）。
struct Dmc {
    enabled: bool,
    irq_enabled: bool,
    loop_flag: bool,
    timer_reload: u16,
    timer: u16,
    addr_load: u16,
    cur_addr: u16,
    bytes_total: u16,
    bytes_remaining: u16,
    bit_buf: u8,
    bits_left: u8,
    output_level: u8,
    silence: bool,
    irq_flag: bool,
    /// 挂起的内存读取请求地址（总线层消费）。
    fetch_request: Option<u16>,
}

impl Dmc {
    fn new() -> Self {
        Self {
            enabled: false,
            irq_enabled: false,
            loop_flag: false,
            timer_reload: DMC_RATE[0],
            timer: 0,
            addr_load: 0xC000,
            cur_addr: 0xC000,
            bytes_total: 1,
            bytes_remaining: 0,
            bit_buf: 0,
            bits_left: 0,
            output_level: 0,
            silence: true,
            irq_flag: false,
            fetch_request: None,
        }
    }

    fn restart(&mut self) {
        self.cur_addr = self.addr_load;
        self.bytes_remaining = self.bytes_total;
        self.silence = true;
    }

    fn clock(&mut self) {
        if self.timer > 0 {
            self.timer -= 1;
            return;
        }
        self.timer = self.timer_reload;
        if self.silence {
            if self.bytes_remaining > 0 && self.fetch_request.is_none() {
                self.fetch_request = Some(self.cur_addr);
            }
            return;
        }
        // 输出一个比特。
        if self.bit_buf & 1 != 0 {
            if self.output_level <= 125 {
                self.output_level += 2;
            }
        } else if self.output_level >= 2 {
            self.output_level -= 2;
        }
        self.bit_buf >>= 1;
        self.bits_left -= 1;
        if self.bits_left == 0 {
            self.bits_left = 8;
            if self.bytes_remaining > 0 {
                self.fetch_request = Some(self.cur_addr);
            } else if self.loop_flag {
                self.restart();
            } else if self.irq_enabled {
                self.irq_flag = true;
            }
            self.silence = true;
        }
    }

    /// 总线层供数（读到的字节）。
    fn supply(&mut self, byte: u8) {
        self.bit_buf = byte;
        self.bits_left = 8;
        self.silence = false;
        self.cur_addr = if self.cur_addr == 0xFFFF { 0x8000 } else { self.cur_addr + 1 };
        self.bytes_remaining -= 1;
    }
}

/// APU 主结构。
pub struct Apu {
    pulse1: Pulse,
    pulse2: Pulse,
    tri: Triangle,
    noise: Noise,
    dmc: Dmc,

    // 帧计数器
    frame_mode5: bool,
    frame_irq_inhibit: bool,
    frame_irq: bool,
    frame_cycles: u32,

    /// 输出分频器（CPU 周期小数累加）。
    decim_acc: f64,
    /// APU 时钟分频切换（pulse/noise 每 2 CPU 周期步进一次）。
    apu_div: u8,
    /// 每输出样本对应的 CPU 周期数。
    cycles_per_sample: f64,
    /// 单极低通状态。
    lp_state: f32,
    /// 输出音量系数（0.0-1.0，UI 设置项；不参与存档）。
    volume: f32,
    /// FDS 声道最近一次输出（由总线层注入，参与混合）。
    fds_level: f32,

    out: SampleRing,

    /// 调试（apu_trace feature）：最近一次 $4015 写值（None = 本 step 无写）。
    #[cfg(feature = "apu_trace")]
    pub last_4015_write: Option<u8>,
}

impl Apu {
    pub fn new() -> Self {
        Apu {
            pulse1: Pulse::new(0),
            pulse2: Pulse::new(1),
            tri: Triangle::new(),
            noise: Noise::new(),
            dmc: Dmc::new(),
            frame_mode5: false,
            frame_irq_inhibit: false,
            frame_irq: false,
            frame_cycles: 0,
            decim_acc: 0.0,
            apu_div: 0,
            #[cfg(feature = "apu_trace")]
            last_4015_write: None,
            cycles_per_sample: CPU_HZ / 44100.0,
            lp_state: 0.0,
            volume: 1.0,
            fds_level: 0.0,
            out: SampleRing::new(),
        }
    }

    /// 设置输出采样率（音频后端初始化后调用一次）。
    pub fn set_output_rate(&mut self, hz: f64) {
        if hz > 0.0 {
            self.cycles_per_sample = CPU_HZ / hz;
        }
    }

    /// 硬件 reset：声道/帧计数器/软混合器状态清零，输出采样率与样本
    /// 环形缓冲保留（缓冲清空防播出旧声音）。
    pub fn reset(&mut self) {
        self.pulse1 = Pulse::new(0);
        self.pulse2 = Pulse::new(1);
        self.tri = Triangle::new();
        self.noise = Noise::new();
        self.dmc = Dmc::new();
        self.frame_mode5 = false;
        self.frame_irq_inhibit = false;
        self.frame_irq = false;
        self.frame_cycles = 0;
        self.decim_acc = 0.0;
        self.apu_div = 0;
        self.lp_state = 0.0;
        self.fds_level = 0.0;
        self.out.clear();
    }

    /// 注入 FDS 声道输出（-1.0..1.0 归一化，总线层每步调用）。
    pub fn set_fds_level(&mut self, v: f32) {
        self.fds_level = v;
    }

    /// 环形缓冲当前样本数。
    pub fn samples_queued(&self) -> usize {
        self.out.len()
    }

    /// 设置输出音量系数（0.0-1.0，超出范围截断）。
    pub fn set_volume(&mut self, v: f32) {
        self.volume = v.clamp(0.0, 1.0);
    }

    /// 当前音量系数。
    pub fn volume(&self) -> f32 {
        self.volume
    }

    pub fn take_samples(&mut self, out: &mut [f32]) -> usize {
        let n = self.out.take(out);
        if self.volume != 1.0 {
            for s in &mut out[..n] {
                *s *= self.volume;
            }
        }
        n
    }

    /// $4015 读：声道长度状态 + IRQ 标志（读清除 frame/dmc IRQ）。
    pub fn read_status(&mut self) -> u8 {
        let mut v = 0u8;
        if self.pulse1.len.counter > 0 { v |= 0x01; }
        if self.pulse2.len.counter > 0 { v |= 0x02; }
        if self.tri.len.counter > 0 { v |= 0x04; }
        if self.noise.len.counter > 0 { v |= 0x08; }
        if self.dmc.bytes_remaining > 0 { v |= 0x10; }
        if self.frame_irq { v |= 0x40; }
        if self.dmc.irq_flag { v |= 0x80; }
        self.frame_irq = false;
        self.dmc.irq_flag = false;
        v
    }

    /// $4015 写：声道使能（禁用时长度计数器清零）。
    pub fn write_enable(&mut self, val: u8) {
        self.pulse1.enabled = val & 1 != 0;
        self.pulse2.enabled = val & 2 != 0;
        self.tri.enabled = val & 4 != 0;
        self.noise.enabled = val & 8 != 0;
        self.dmc.enabled = val & 0x10 != 0;
        if !self.pulse1.enabled {
            self.pulse1.len.counter = 0;
        }
        if !self.pulse2.enabled {
            self.pulse2.len.counter = 0;
        }
        if !self.tri.enabled {
            self.tri.len.counter = 0;
        }
        if !self.noise.enabled {
            self.noise.len.counter = 0;
        }
        if !self.dmc.enabled {
            self.dmc.bytes_remaining = 0;
            self.dmc.silence = true;
        } else if self.dmc.bytes_remaining == 0 {
            self.dmc.restart();
        }
        self.dmc.irq_flag = false;
    }

    /// $4000-$4017 寄存器写（$4014/$4016 由总线层处理）。
    pub fn write_reg(&mut self, addr: u16, val: u8) {
        // 调试（apu_trace feature）：记录最近一次 $4015 写，供 CPU 层关联 PC。
        #[cfg(feature = "apu_trace")]
        if addr == 0x4015 {
            self.last_4015_write = Some(val);
        }
        match addr {
            0x4000 => {
                let p = &mut self.pulse1;
                p.duty = val >> 6;
                p.len.halt = val & 0x20 != 0;
                p.env.constant = val & 0x10 != 0;
                p.env.volume = val & 0x0F;
                p.env.loop_flag = val & 0x20 != 0;
            }
            0x4001 => {
                let p = &mut self.pulse1;
                p.sweep_enabled = val & 0x80 != 0;
                p.sweep_period = (val >> 4) & 7;
                p.sweep_negate = val & 0x08 != 0;
                p.sweep_divider = (val & 7) + 1;
                p.sweep_reload = true;
            }
            0x4002 => self.pulse1.timer_reload = (self.pulse1.timer_reload & 0xFF00) | val as u16,
            0x4003 => {
                let p = &mut self.pulse1;
                p.timer_reload = (p.timer_reload & 0x00FF) | ((val as u16 & 7) << 8);
                p.duty_pos = 0;
                p.len.load(val >> 3);
                p.env.start = true;
            }
            0x4004 => {
                let p = &mut self.pulse2;
                p.duty = val >> 6;
                p.len.halt = val & 0x20 != 0;
                p.env.constant = val & 0x10 != 0;
                p.env.volume = val & 0x0F;
                p.env.loop_flag = val & 0x20 != 0;
            }
            0x4005 => {
                let p = &mut self.pulse2;
                p.sweep_enabled = val & 0x80 != 0;
                p.sweep_period = (val >> 4) & 7;
                p.sweep_negate = val & 0x08 != 0;
                p.sweep_divider = (val & 7) + 1;
                p.sweep_reload = true;
            }
            0x4006 => self.pulse2.timer_reload = (self.pulse2.timer_reload & 0xFF00) | val as u16,
            0x4007 => {
                let p = &mut self.pulse2;
                p.timer_reload = (p.timer_reload & 0x00FF) | ((val as u16 & 7) << 8);
                p.duty_pos = 0;
                p.len.load(val >> 3);
                p.env.start = true;
            }
            0x4008 => {
                self.tri.control = val & 0x80 != 0;
                self.tri.linear_reload = val & 0x7F;
            }
            0x400A => self.tri.timer_reload = (self.tri.timer_reload & 0xFF00) | val as u16,
            0x400B => {
                self.tri.timer_reload = (self.tri.timer_reload & 0x00FF) | ((val as u16 & 7) << 8);
                self.tri.len.load(val >> 3);
                self.tri.linear_start = true;
            }
            0x400C => {
                self.noise.len.halt = val & 0x20 != 0;
                self.noise.env.constant = val & 0x10 != 0;
                self.noise.env.volume = val & 0x0F;
                self.noise.env.loop_flag = val & 0x20 != 0;
            }
            0x400E => {
                self.noise.mode_short = val & 0x80 != 0;
                self.noise.timer_reload = NOISE_PERIOD[(val & 0x0F) as usize];
            }
            0x400F => {
                self.noise.len.load(val >> 3);
                self.noise.env.start = true;
            }
            0x4010 => {
                self.dmc.irq_enabled = val & 0x80 != 0;
                if val & 0x80 == 0 {
                    self.dmc.irq_flag = false;
                }
                self.dmc.loop_flag = val & 0x40 != 0;
                self.dmc.timer_reload = DMC_RATE[(val & 0x0F) as usize];
            }
            0x4011 => self.dmc.output_level = val & 0x7F,
            0x4012 => self.dmc.addr_load = 0xC000 | ((val as u16) << 6),
            0x4013 => {
                self.dmc.bytes_total = (val as u16) * 16 + 1;
                self.dmc.bytes_remaining = self.dmc.bytes_total;
            }
            0x4015 => self.write_enable(val),
            0x4017 => {
                self.frame_mode5 = val & 0x80 != 0;
                self.frame_irq_inhibit = val & 0x40 != 0;
                if self.frame_irq_inhibit {
                    self.frame_irq = false;
                }
                self.frame_cycles = 0;
                // 5 步模式写入后立即 clock quarter+half（近似：忽略 3 周期内判定）。
                if self.frame_mode5 {
                    self.quarter_frame();
                    self.half_frame();
                }
            }
            _ => {}
        }
    }

    /// CPU IRQ 输入电平（frame IRQ ∨ DMC IRQ）。
    pub fn irq_line(&self) -> bool {
        (self.frame_irq && !self.frame_irq_inhibit) || self.dmc.irq_flag
    }

    /// 取走挂起的 DMC 内存读取请求。
    pub fn take_dmc_fetch(&mut self) -> Option<u16> {
        self.dmc.fetch_request.take()
    }

    /// 总线层供数：DMC 样本字节。
    pub fn dmc_supply(&mut self, byte: u8) {
        self.dmc.supply(byte);
    }

    fn quarter_frame(&mut self) {
        self.pulse1.env.quarter();
        self.pulse2.env.quarter();
        self.tri.quarter();
        self.noise.env.quarter();
    }

    fn half_frame(&mut self) {
        self.pulse1.half();
        self.pulse2.half();
        self.tri.len.half();
        self.noise.len.half();
    }

    /// 推进 1 个 CPU 周期（帧计数器、声道计时器）。
    pub fn clock_cycle(&mut self) {
        // 帧计数器。
        self.frame_cycles += 1;
        if !self.frame_mode5 {
            match self.frame_cycles {
                7457 => self.quarter_frame(),
                14913 => {
                    self.quarter_frame();
                    self.half_frame();
                }
                22371 => self.quarter_frame(),
                29829 => {
                    if !self.frame_irq_inhibit {
                        self.frame_irq = true;
                    }
                }
                29830 => {
                    self.quarter_frame();
                    self.half_frame();
                    self.frame_cycles = 0;
                }
                _ => {}
            }
        } else {
            match self.frame_cycles {
                7457 => self.quarter_frame(),
                14913 => {
                    self.quarter_frame();
                    self.half_frame();
                }
                22371 => self.quarter_frame(),
                37281 => {
                    self.quarter_frame();
                    self.half_frame();
                    self.frame_cycles = 0;
                }
                _ => {}
            }
        }

        // 声道计时器。pulse/noise 计时器以 APU 时钟（CPU/2）步进：
        // 每 2 个 CPU 周期递减一次；triangle/DMC 每 CPU 周期。
        self.apu_div ^= 1;
        if self.apu_div == 0 {
            for p in [&mut self.pulse1, &mut self.pulse2] {
                if p.timer == 0 {
                    p.timer = p.timer_reload;
                    p.duty_pos = p.duty_pos.wrapping_sub(1) & 7;
                } else {
                    p.timer -= 1;
                }
            }
            if self.noise.timer == 0 {
                self.noise.timer = self.noise.timer_reload;
                let tap = if self.noise.mode_short { 6 } else { 1 };
                let fb = (self.noise.shift ^ (self.noise.shift >> tap)) & 1;
                self.noise.shift = (self.noise.shift >> 1) | (fb << 14);
            } else {
                self.noise.timer -= 1;
            }
        }
        if self.tri.timer == 0 {
            self.tri.timer = self.tri.timer_reload;
            if self.tri.linear > 0 && self.tri.len.counter > 0 {
                self.tri.duty_pos = (self.tri.duty_pos + 1) & 31;
            }
        } else {
            self.tri.timer -= 1;
        }
        if self.noise.timer == 0 {
            self.noise.timer = self.noise.timer_reload;
            let tap = if self.noise.mode_short { 6 } else { 1 };
            let fb = (self.noise.shift ^ (self.noise.shift >> tap)) & 1;
            self.noise.shift = (self.noise.shift >> 1) | (fb << 14);
        } else {
            self.noise.timer -= 1;
        }
        self.dmc.clock();

        // 降采样：产出输出样本（混合 + 单极低通）。
        self.decim_acc += 1.0;
        while self.decim_acc >= self.cycles_per_sample {
            self.decim_acc -= self.cycles_per_sample;
            let s = self.mix();
            self.lp_state += 0.90 * (s - self.lp_state);
            self.out.push(self.lp_state);
        }
    }

    /// 推进 n 个 CPU 周期（样本产出在 [`Self::clock_cycle`] 内完成）。
    pub fn clock_cpu(&mut self, n: u16) {
        for _ in 0..n {
            self.clock_cycle();
        }
    }

    /// 混合当前各声道输出（线性近似权重）。
    fn mix(&self) -> f32 {
        let p1 = f32::from(self.pulse1.out()) / 15.0;
        let p2 = f32::from(self.pulse2.out()) / 15.0;
        let tri = f32::from(self.tri.out()) / 15.0;
        let noise = f32::from(self.noise.out()) / 15.0;
        let dmc = f32::from(self.dmc.output_level) / 127.0;
        0.15 * p1 + 0.15 * p2 + 0.17 * tri + 0.12 * noise + 0.07 * dmc + 0.15 * self.fds_level
    }
}

impl Default for Apu {
    fn default() -> Self {
        Self::new()
    }
}

// ---- 存档状态序列化（读档失败不破坏现场：先读临时再统一赋值）----

impl Envelope {
    fn save(&self, w: &mut crate::savestate::StateWriter) {
        w.write_u8(self.volume);
        w.write_bool(self.constant);
        w.write_bool(self.loop_flag);
        w.write_bool(self.start);
        w.write_u8(self.divider);
        w.write_u8(self.decay);
    }
    fn load(&mut self, r: &mut crate::savestate::StateReader) -> Res2 {
        let (volume, constant, loop_flag, start, divider, decay) = (
            r.read_u8()?,
            r.read_bool()?,
            r.read_bool()?,
            r.read_bool()?,
            r.read_u8()?,
            r.read_u8()?,
        );
        self.volume = volume;
        self.constant = constant;
        self.loop_flag = loop_flag;
        self.start = start;
        self.divider = divider;
        self.decay = decay;
        Ok(())
    }
}

impl LengthCounter {
    fn save(&self, w: &mut crate::savestate::StateWriter) {
        w.write_u8(self.counter);
        w.write_bool(self.halt);
    }
    fn load_ss(&mut self, r: &mut crate::savestate::StateReader) -> Res2 {
        let (counter, halt) = (r.read_u8()?, r.read_bool()?);
        self.counter = counter;
        self.halt = halt;
        Ok(())
    }
}

impl Pulse {
    fn save(&self, w: &mut crate::savestate::StateWriter) {
        w.write_bool(self.enabled);
        w.write_u8(self.duty);
        w.write_u8(self.duty_pos);
        w.write_u16(self.timer_reload);
        w.write_u16(self.timer);
        self.env.save(w);
        self.len.save(w);
        w.write_bool(self.sweep_enabled);
        w.write_bool(self.sweep_negate);
        w.write_u8(self.sweep_period);
        w.write_u8(self.sweep_divider);
        w.write_bool(self.sweep_reload);
    }
    fn load(&mut self, r: &mut crate::savestate::StateReader) -> Res2 {
        let (enabled, duty, duty_pos, timer_reload, timer) = (
            r.read_bool()?,
            r.read_u8()?,
            r.read_u8()?,
            r.read_u16()?,
            r.read_u16()?,
        );
        self.env.load(r)?;
        self.len.load_ss(r)?;
        let (sweep_enabled, sweep_negate, sweep_period, sweep_divider, sweep_reload) = (
            r.read_bool()?,
            r.read_bool()?,
            r.read_u8()?,
            r.read_u8()?,
            r.read_bool()?,
        );
        self.enabled = enabled;
        self.duty = duty;
        self.duty_pos = duty_pos;
        self.timer_reload = timer_reload;
        self.timer = timer;
        self.sweep_enabled = sweep_enabled;
        self.sweep_negate = sweep_negate;
        self.sweep_period = sweep_period;
        self.sweep_divider = sweep_divider;
        self.sweep_reload = sweep_reload;
        Ok(())
    }
}

impl Triangle {
    fn save(&self, w: &mut crate::savestate::StateWriter) {
        w.write_bool(self.enabled);
        w.write_u16(self.timer_reload);
        w.write_u16(self.timer);
        w.write_u8(self.duty_pos);
        self.len.save(w);
        w.write_u8(self.linear);
        w.write_u8(self.linear_reload);
        w.write_bool(self.linear_start);
        w.write_bool(self.control);
    }
    fn load(&mut self, r: &mut crate::savestate::StateReader) -> Res2 {
        let (enabled, timer_reload, timer, duty_pos) =
            (r.read_bool()?, r.read_u16()?, r.read_u16()?, r.read_u8()?);
        self.len.load_ss(r)?;
        let (linear, linear_reload, linear_start, control) = (
            r.read_u8()?,
            r.read_u8()?,
            r.read_bool()?,
            r.read_bool()?,
        );
        self.enabled = enabled;
        self.timer_reload = timer_reload;
        self.timer = timer;
        self.duty_pos = duty_pos;
        self.linear = linear;
        self.linear_reload = linear_reload;
        self.linear_start = linear_start;
        self.control = control;
        Ok(())
    }
}

impl Noise {
    fn save(&self, w: &mut crate::savestate::StateWriter) {
        w.write_bool(self.enabled);
        w.write_u16(self.timer_reload);
        w.write_u16(self.timer);
        w.write_u16(self.shift);
        w.write_bool(self.mode_short);
        self.env.save(w);
        self.len.save(w);
    }
    fn load(&mut self, r: &mut crate::savestate::StateReader) -> Res2 {
        let (enabled, timer_reload, timer, shift, mode_short) = (
            r.read_bool()?,
            r.read_u16()?,
            r.read_u16()?,
            r.read_u16()?,
            r.read_bool()?,
        );
        self.env.load(r)?;
        self.len.load_ss(r)?;
        self.enabled = enabled;
        self.timer_reload = timer_reload;
        self.timer = timer;
        self.shift = shift;
        self.mode_short = mode_short;
        Ok(())
    }
}

impl Dmc {
    fn save(&self, w: &mut crate::savestate::StateWriter) {
        w.write_bool(self.enabled);
        w.write_bool(self.irq_enabled);
        w.write_bool(self.loop_flag);
        w.write_u16(self.timer_reload);
        w.write_u16(self.timer);
        w.write_u16(self.addr_load);
        w.write_u16(self.cur_addr);
        w.write_u16(self.bytes_total);
        w.write_u16(self.bytes_remaining);
        w.write_u8(self.bit_buf);
        w.write_u8(self.bits_left);
        w.write_u8(self.output_level);
        w.write_bool(self.silence);
        w.write_bool(self.irq_flag);
        match self.fetch_request {
            Some(a) => {
                w.write_bool(true);
                w.write_u16(a);
            }
            None => w.write_bool(false),
        }
    }
    fn load(&mut self, r: &mut crate::savestate::StateReader) -> Res2 {
        let (enabled, irq_enabled, loop_flag, timer_reload, timer) = (
            r.read_bool()?,
            r.read_bool()?,
            r.read_bool()?,
            r.read_u16()?,
            r.read_u16()?,
        );
        let (addr_load, cur_addr, bytes_total, bytes_remaining) = (
            r.read_u16()?,
            r.read_u16()?,
            r.read_u16()?,
            r.read_u16()?,
        );
        let (bit_buf, bits_left, output_level, silence, irq_flag) = (
            r.read_u8()?,
            r.read_u8()?,
            r.read_u8()?,
            r.read_bool()?,
            r.read_bool()?,
        );
        let has_fetch = r.read_bool()?;
        let fetch_request = if has_fetch { Some(r.read_u16()?) } else { None };
        self.enabled = enabled;
        self.irq_enabled = irq_enabled;
        self.loop_flag = loop_flag;
        self.timer_reload = timer_reload;
        self.timer = timer;
        self.addr_load = addr_load;
        self.cur_addr = cur_addr;
        self.bytes_total = bytes_total;
        self.bytes_remaining = bytes_remaining;
        self.bit_buf = bit_buf;
        self.bits_left = bits_left;
        self.output_level = output_level;
        self.silence = silence;
        self.irq_flag = irq_flag;
        self.fetch_request = fetch_request;
        Ok(())
    }
}

type Res2 = Result<(), crate::savestate::StateError>;

impl Apu {
    /// 序列化 APU 状态（五声道 + 帧计数器 + 输出分频器）。
    /// 输出环形缓冲不存档（音频续播自然过渡），读/写指针随缓冲重置。
    pub fn save_state(&mut self, w: &mut crate::savestate::StateWriter) {
        self.pulse1.save(w);
        self.pulse2.save(w);
        self.tri.save(w);
        self.noise.save(w);
        self.dmc.save(w);
        w.write_bool(self.frame_mode5);
        w.write_bool(self.frame_irq_inhibit);
        w.write_bool(self.frame_irq);
        w.write_u32(self.frame_cycles);
        w.write_f64(self.decim_acc);
        w.write_u8(self.apu_div);
        w.write_f64(self.cycles_per_sample);
        w.write_f32(self.lp_state);
        w.write_f32(self.fds_level);
    }

    /// 从存档恢复 APU 状态。
    pub fn load_state(&mut self, r: &mut crate::savestate::StateReader) -> Res2 {
        self.pulse1.load(r)?;
        self.pulse2.load(r)?;
        self.tri.load(r)?;
        self.noise.load(r)?;
        self.dmc.load(r)?;
        let (frame_mode5, frame_irq_inhibit, frame_irq, frame_cycles, decim_acc, apu_div, cycles_per_sample, lp_state, fds_level) = (
            r.read_bool()?,
            r.read_bool()?,
            r.read_bool()?,
            r.read_u32()?,
            r.read_f64()?,
            r.read_u8()?,
            r.read_f64()?,
            r.read_f32()?,
            r.read_f32()?,
        );
        self.frame_mode5 = frame_mode5;
        self.frame_irq_inhibit = frame_irq_inhibit;
        self.frame_irq = frame_irq;
        self.frame_cycles = frame_cycles;
        self.decim_acc = decim_acc;
        self.apu_div = apu_div;
        self.cycles_per_sample = cycles_per_sample;
        self.lp_state = lp_state;
        self.fds_level = fds_level;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pulse_basic_square() {
        let mut apu = Apu::new();
        // 脉冲1：duty=2、周期=8、恒定音量15、长度满。
        apu.write_enable(0x01);
        apu.write_reg(0x4000, 0xBF); // duty 2, constant, volume 15
        apu.write_reg(0x4002, 8);
        apu.write_reg(0x4003, 0x08); // 长度 index 1 = 254
        // 推进若干周期，混合输出应非零（有时段占高电平）。
        apu.clock_cpu(1000);
        let mut buf = [0f32; 32];
        let n = apu.take_samples(&mut buf);
        assert!(n > 0);
        assert!(buf[..n].iter().any(|&s| s > 0.01), "脉冲输出应非零");
    }

    #[test]
    fn length_counter_and_status() {
        let mut apu = Apu::new();
        apu.write_enable(0x0F);
        apu.write_reg(0x4003, 0x08); // 脉冲1 长度 254
        assert_eq!(apu.read_status() & 1, 1);
        // 4 步模式跑一整帧（29830 周期）×多次，长度按 120Hz 递减到 0。
        for _ in 0..150 {
            apu.clock_cpu(29830);
        }
        assert_eq!(apu.read_status() & 1, 0, "长度计数器应递减至 0");
    }

    #[test]
    fn frame_irq_set_and_cleared_by_read() {
        let mut apu = Apu::new();
        apu.clock_cpu(29830);
        assert_eq!(apu.read_status() & 0x40, 0x40, "4 步模式应置 frame IRQ");
        assert_eq!(apu.read_status() & 0x40, 0, "读后应清除");
    }

    #[test]
    fn irq_inhibit_disables_frame_irq() {
        let mut apu = Apu::new();
        apu.write_reg(0x4017, 0x40); // inhibit
        apu.clock_cpu(29830);
        assert_eq!(apu.read_status() & 0x40, 0);
    }

    #[test]
    fn triangle_outputs_ramp() {
        let mut apu = Apu::new();
        apu.write_enable(0x04);
        apu.write_reg(0x4008, 0x7F); // control=1, linear=127
        apu.write_reg(0x400A, 1);
        apu.write_reg(0x400B, 0xF8); // 长度满
        // 线性计数器在首个 quarter frame（7457 周期）才重载，先静音后出声。
        apu.clock_cpu(30000);
        let mut buf = [0f32; 512];
        let n = apu.take_samples(&mut buf);
        assert!(n > 0);
        assert!(buf[..n].iter().any(|&s| s > 0.05), "三角波应输出非零");
    }

    #[test]
    fn dmc_output_changes_level() {
        let mut apu = Apu::new();
        apu.write_enable(0x10);
        apu.write_reg(0x4010, 0x0F); // rate 54, no irq
        apu.write_reg(0x4012, 0x00); // $C000
        apu.write_reg(0x4013, 0x01); // 17 bytes
        // 供给一个全 1 字节：输出电平应上升。
        apu.dmc_supply(0xFF);
        let mut level_before = 0u8;
        for _ in 0..8 {
            apu.clock_cycle();
        }
        let _ = level_before;
        assert!(apu.dmc.output_level > 0, "全 1 字节应抬升 DMC 输出电平");
    }

    #[test]
    fn ring_buffer_wraps() {
        let mut apu = Apu::new();
        for _ in 0..(RING_CAP + 100) {
            apu.out.push(0.5);
        }
        let mut buf = [0f32; RING_CAP];
        let n = apu.take_samples(&mut buf);
        assert!(n <= RING_CAP);
        assert!(buf[..n].iter().all(|&s| s == 0.5));
    }
}
