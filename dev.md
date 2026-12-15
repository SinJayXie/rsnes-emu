# rsnes-emu 开发技术规格说明书

**文档版本**：v1.0  
**编制部门**：研发部  
**编制人**：开发经理  
**生效日期**：2026-11-05  
**适用范围**：rsnes-emu 核心模拟层开发、GPUI 前端开发、测试与质量团队  
**文档目的**：明确核心模块的技术实现方案、算法细节、接口契约与验收标准，统一开发规范，保障模拟精度、性能与前端体验的落地质量

---

## 一、整体架构与开发规范

### 1.1 三层解耦架构

项目采用 `核心层-抽象层-UI层` 完全解耦架构，各层通过 trait 与通道通信，禁止跨层直接调用内部状态。

```
rsnes-core        // 纯模拟核心，无UI依赖，可独立编译测试
├── cpu           // 6502 周期级CPU
├── ppu           // 2C02 逐像素PPU
├── apu           // 2A03 音频处理器 + 扩展声道
├── mapper        // 卡带映射抽象 + 各Mapper实现
├── fds           // FDS磁碟系统 + 波表音频
├── input         // 控制器抽象
└── save_state    // 状态序列化与倒带

rsnes-platform    // 平台抽象层
├── audio_backend // cpal 音频输出
├── input_backend // gilrs 手柄驱动
└── time          // 高精度时钟

rsnes-ui-gpui     // GPUI 前端层
├── views         // 主窗口、游戏视图、设置面板
├── render        // 自定义Shader渲染管线
└── widgets       // 调试器、TAS编辑器组件
```

> 生产构建下上述每个模块 crate 各自编译为动态库（`.dll`/`.dylib`/`.so`），禁止将全部模块静态合并为单个 rlib 可执行文件；开发构建可选 rlib。详见第八章。

### 1.2 核心开发规范

1. **零运行时依赖**：核心层仅依赖 Rust 标准库与 serde/bincode，禁止引入 GUI、系统调用类依赖
2. **确定性优先**：所有模拟逻辑必须可复现，相同输入+相同初始状态必须产生完全一致输出，保障 TAS 与倒带功能
3. **测试驱动**：核心模块单元测试覆盖率 ≥ 90%，关键算法必须通过官方测试 ROM 验证
4. **性能红线**：单帧全系统模拟耗时 ≤ 0.3ms（x86_64 中端CPU），禁止在热路径使用动态分发、堆分配、锁同步
5. **产物形态**：生产环境禁止 rlib 单文件静态链接，各模块必须编译为动态库；开发环境可选择 rlib 以换取内联与调试便利

---

## 二、核心模块一：PPU 逐像素渲染算法

### 2.1 设计目标

实现 Ricoh 2C02 PPU 的周期级精确模拟，逐像素还原硬件渲染行为，通过 NesDev 全套 PPU 测试 ROM，兼容所有依赖中帧扫描、精灵 0 命中、滚动 trick 的游戏。

### 2.2 硬件时序模型

基于 NesDev 官方硬件规格，建立精确时钟模型：

- 时钟域：PPU 时钟频率 = 3 × CPU 时钟频率（NTSC 下 5.3693175 MHz）
- 帧结构：单帧 262 条扫描线，每条扫描线 341 个 PPU 周期，其中 0-255 为可见像素周期，256-340 为水平空白期，341 为空闲周期
- 可见区域：扫描线 0-239 为有效画面，扫描线 241-260 为垂直空白（VBlank），触发 NMI 中断

### 2.3 核心数据结构

```
pub struct Ppu {
    // 内部寄存器
    v: u16,          // 当前VRAM地址（15位）
    t: u16,          // 临时VRAM地址（滚动缓冲）
    fine_x: u8,      // 精细X滚动（3位）
    write_toggle: bool, // $2005/$2006 写入切换标志
    
    // 渲染流水线寄存器
    bg_pattern_low: u8,   // 背景图案低位移位寄存器
    bg_pattern_high: u8,  // 背景图案高位移位寄存器
    bg_attr_low: u8,      // 属性低位移位寄存器
    bg_attr_high: u8,     // 属性高位移位寄存器
    
    // 精灵系统
    oam: [u8; 256],       // 主OAM内存
    secondary_oam: [Sprite; 8], // 次OAM，当前扫描线8个精灵
    sprite_pattern_latch: [u8; 8], // 精灵图案锁存
    sprite_x_counter: [u8; 8],     // 精灵X计数器
    
    // 状态与输出
    status: PpuStatus,
    frame_buffer: [u8; 256 * 240 * 4], // RGBA输出缓冲
    cycle: u16,         // 当前扫描线周期
    scanline: u16,      // 当前扫描线号
}
```

### 2.4 逐像素渲染主算法

#### 2.4.1 主循环总控

采用单周期步进模型，每调用 `ppu.clock()` 推进 1 个 PPU 周期，同步完成渲染与寄存器更新，与 CPU 周期严格 3:1 对齐。

```
pub fn clock(&mut self) {
    match self.scanline {
        0..=239 => self.render_visible_scanline(),
        240 => self.post_render(),
        241..=260 => self.vblank(),
        261 => self.pre_render(),
    }
    
    self.cycle += 1;
    if self.cycle == 341 {
        self.cycle = 0;
        self.scanline = (self.scanline + 1) % 262;
    }
}
```

#### 2.4.2 背景渲染流水线

可见周期内，每 8 个周期完成 1 个背景瓦片的取指流水线，每个周期移位寄存器右移 1 位，输出 1 个背景像素。

1. **取指阶段（每8周期循环）**：
   - 周期 1：读取名字表字节，得到瓦片编号
   - 周期 2：读取属性表字节，得到瓦片调色板
   - 周期 3：读取图案表低位字节
   - 周期 4：读取图案表高位字节
   - 周期 5-8：数据打入移位寄存器，准备输出
2. **像素输出阶段（每个周期）**：
4 个移位寄存器同时右移 1 位，根据 `fine_x` 选择对应位，组合为 4 位背景像素索引（2位图案 + 2位属性），查表得到最终颜色。

#### 2.4.3 精灵渲染流水线

1. **OAM 评估（HBlank 期）**：
水平空白期间遍历主 OAM，筛选出 Y 坐标与下一条扫描线相交的精灵，最多存入 8 个到次 OAM；超过 8 个时设置精灵溢出标志。
2. **图案预取（HBlank 末期）**：
为次 OAM 中的 8 个精灵预取图案数据，存入各自的移位锁存器。
3. **像素输出阶段**：
每个周期递减所有精灵的 X 计数器，计数器归零时开始输出精灵像素；优先级判定逻辑：非透明精灵优先于背景，精灵 0 与背景非透明像素重叠时置位精灵 0 命中标志。

#### 2.4.4 像素最终合成

每个周期末执行像素仲裁：

1. 若精灵像素非透明且优先级为前景，输出精灵颜色
2. 若背景像素非透明，输出背景颜色
3. 否则输出调色板第 0 号背景色
4. 同步检测精灵 0 命中条件，精确到单周期

### 2.5 关键技术难点实现

1. **精细滚动**：通过 `v` 寄存器的粗滚动 + `fine_x` 的像素级偏移，支持逐周期滚动切换，完美还原《超级马里奥3》的水平滚动、《恶魔城》的垂直滚动效果。
2. **扫描线预取**：预渲染扫描线（261号）完成首行瓦片的预取，保证第 0 条可见扫描线输出正确。
3. **VRAM 读写延迟**：模拟 $2007 读写的 1 周期延迟，还原硬件读取缓冲行为。

### 2.6 性能优化策略

- 预计算 512 色调色板查找表，运行时直接索引，无实时颜色计算
- 移位寄存器操作使用位运算替代循环，单周期渲染零分支
- 精灵评估使用固定数组 + 指针偏移，避免动态分配与排序
- 热路径全部使用静态分发，禁止 dyn trait 动态调用

### 2.7 验收标准

1. 功能验证：100% 通过 `nestest`、`sprite_hit_timing`、`scanline_timing`、`scroll_trick` 全套测试 ROM
2. 兼容性：《忍者蛙》《恶魔城3》《超级马里奥3》等极限游戏无画面 glitch、无逻辑错误
3. 性能：单帧 262 扫描线全周期模拟耗时 ≤ 0.3ms（x86_64 @ 3GHz）

---

## 三、核心模块二：FDS 波表声道合成

### 3.1 设计目标

精确模拟 RP2C33 芯片的波表音频声道，完整支持 64 步自定义波形、相位调制单元、音量包络，与主 APU 周期同步，输出音质达到硬件级还原度。

### 3.2 硬件抽象与寄存器映射

FDS 音频单元挂载于 CPU $4040-$4097 地址空间，核心寄存器如下：

| 地址范围 | 功能 | 位定义 |
| --- | --- | --- |
| $4040-$407F | 波表 RAM | 64 × 6bit 波形样本 |
| $4080 | 音量包络 | D7：波形写入使能；D5-D0：音量值 |
| $4082-$4083 | 波频率 | 12 位频率累加器增量 |
| $4084 | 调制包络 | 调制深度与速度 |
| $4086-$4087 | 调制频率 | 12 位调制累加器增量 |
| $4088 | 调制表写入 | 32 × 6bit 调制表 |
| $4090 | 主音量控制 | 总音量与声道使能 |

### 3.3 波表合成核心算法

#### 3.3.1 相位累加器模型

采用 NCO（数字控制振荡器）模型，每 CPU 周期更新一次波累加器：

```
wave_accumulator += wave_frequency
wave_index = wave_accumulator >> 8  // 高6位作为波表索引
sample = wave_ram[wave_index]      // 6bit 原始采样值
```

- 波累加器为 20 位定点数，低 14 位为小数部分，高 6 位为波表索引
- 频率为 12 位，对应 1.79 MHz 时钟下 27 Hz ~ 111.8 kHz 输出范围
- 波形写入使能关闭时，波表 RAM 只读；开启时暂停波形输出，允许 CPU 改写波形

#### 3.3.2 音量包络

独立的音量衰减单元，支持线性衰减与保持模式，与方波声道包络逻辑一致，最终输出采样 = 原始采样 × 包络音量 × 主音量。

### 3.4 相位调制单元实现

调制单元是 FDS 音色的核心，通过调制表对波频率进行动态偏移，产生类似 FM 的音色效果。

#### 3.4.1 调制累加器

每 16 个 CPU 周期累加一次调制频率，累加器高 5 位作为调制表索引：

```
mod_accumulator += mod_frequency  // 每16 CPU周期执行一次
mod_index = mod_accumulator >> 11 // 高5位索引32项调制表
mod_offset = mod_table[mod_index] // 6bit 有符号偏移值
```

#### 3.4.2 调制生效逻辑

调制偏移量作用于波累加器的增量，实现相位调制：

```
effective_freq = wave_frequency + (mod_offset * mod_depth)
wave_accumulator += effective_freq
```

- 调制深度由调制包络寄存器控制，共 8 级
- 调制表为 32 项 6bit 有符号整数，范围 -32 ~ +31
- 调制单元可独立关闭，关闭时输出纯波表音色

### 3.5 与主 APU 的集成

1. **周期同步**：FDS 声道随 CPU 周期同步步进，与 APU 五声道共享相同时钟基准
2. **音频混合**：FDS 输出采样与 APU 五声道采样线性混合，经低通滤波后写入环形音频缓冲区
3. **采样率转换**：原生 1.79 MHz 采样率通过线性插值降采样至 44.1kHz / 48kHz 输出，保证无混叠
4. **磁盘操作同步**：FDS 磁盘读写的 DMA 周期窃取同步作用于音频单元，还原真实加载时的音频卡顿

### 3.6 验收标准

1. 功能验证：通过 `fds_audio_test` 全套测试 ROM，寄存器行为、调制时序与硬件一致
2. 音质验证：《塞尔达传说》《银河战士》FDS 版音色与真机无可闻差异
3. 稳定性：连续运行 1 小时无爆音、无音高漂移、无内存泄漏

---

## 四、核心模块三：GPUI 自定义 Shader 接入

### 4.1 设计目标

基于 GPUI 底层 wgpu 渲染管线，实现自定义游戏画面渲染节点，支持 GPU 加速的 CRT、NTSC、扫描线等滤镜效果，零 CPU 额外开销，与 GPUI UI 渲染无缝融合，保持原生桌面应用质感。

### 4.2 技术原理

GPUI 底层基于 wgpu 实现跨平台 GPU 渲染，通过自定义 `RenderElement` 接入渲染管线，将模拟器输出的 RGBA 帧缓冲上传为 GPU 纹理，经自定义 WGSL Shader 处理后输出到窗口画布。

### 4.3 核心实现步骤

#### 4.3.1 自定义 GameView 元素

实现 GPUI 的 `RenderElement` trait，封装游戏渲染的全部 GPU 资源与状态：

```
pub struct GameView {
    frame_texture: Option<Texture>,
    render_pipeline: RenderPipeline,
    bind_group: BindGroup,
    uniform_buffer: Buffer,
    filter_params: FilterUniforms,
}

impl RenderElement for GameView {
    fn draw(&mut self, cx: &mut ElementContext, bounds: Rect<f32>) {
        // 1. 从通道拉取最新帧数据
        if let Ok(frame_data) = self.frame_rx.try_recv() {
            self.update_texture(frame_data, cx.gpu_device());
        }
        
        // 2. 更新滤镜参数Uniform
        self.update_uniforms(cx.gpu_device());
        
        // 3. 提交渲染Pass
        let pass = cx.begin_render_pass(bounds);
        pass.set_pipeline(&self.render_pipeline);
        pass.set_bind_group(0, &self.bind_group, &[]);
        pass.draw(0..6, 0..1);
    }
}
```

#### 4.3.2 纹理资源管理

1. **纹理创建**：初始化时创建 256×240 的 RGBA8 纹理，格式与模拟器帧缓冲完全对齐
2. **增量更新**：每帧仅更新纹理数据，不重建纹理资源，使用 `queue.write_texture` 批量上传
3. **采样器配置**：默认最近邻采样，保证像素锐利；滤镜模式下可切换双线性采样

#### 4.3.3 Shader 管线设计

采用可插拔的多级 Shader 架构，支持运行时切换滤镜组合：

1. **顶点着色器**：全屏四边形，传递 UV 坐标，支持整数缩放、宽高比校正、过扫描裁剪
2. **片段着色器管线**：
   - 基础采样阶段：读取原始帧纹理
   - 像素处理阶段：扫描线、栅格、曲率计算
   - 信号模拟阶段：NTSC 色彩串扰、亮度模糊
   - 后期调色阶段：色温、对比度、伽马校正

#### 4.3.4 WGSL 核心片段示例（CRT 扫描线）

```
@fragment
fn fs_main(@location(0) uv: vec2<f32>) -> vec4<f32> {
    // 采样原始像素
    let color = textureSample(base_texture, nearest_sampler, uv).rgb;
    
    // 扫描线计算
    let scanline_y = floor(uv.y * 240.0);
    let scanline_intensity = 0.8 + 0.2 * sin(scanline_y * 3.14159);
    
    // 栅格效果
    let mask_x = fract(uv.x * 256.0 * 3.0);
    let mask = step(0.33, mask_x) * step(0.66, mask_x);
    
    // 应用效果
    let out_color = color * scanline_intensity * (0.8 + 0.2 * mask);
    return vec4(out_color, 1.0);
}
```

### 4.4 性能优化策略

1. **资源复用**：纹理、管线、绑定组初始化一次创建，运行时仅更新数据，避免 GPU 资源分配开销
2. **帧率同步**：渲染与 GPUI 垂直同步对齐，模拟器线程独立运行，UI 线程仅展示最新帧，允许丢帧
3. **批量提交**：所有渲染指令批量提交到 GPU 队列，减少 CPU-GPU 通信次数
4. **降级方案**：低端设备自动关闭高级滤镜，降级为基础纹理渲染，保证 60fps 流畅运行

### 4.5 验收标准

1. 功能指标：支持整数缩放、4:3 宽高比、CRT 扫描线、NTSC 模拟 4 类基础滤镜
2. 性能指标：4K 分辨率下开启全量滤镜，GPU 占用 ≤ 10%，稳定 60fps
3. 兼容性指标：Windows/macOS/Linux 三平台渲染效果一致，无驱动兼容性问题
4. 集成指标：与 GPUI 菜单栏、设置面板、调试窗口无缝叠加，无渲染层级冲突

---

## 五、联调与测试方案

### 5.1 模块级测试

- 核心层：单元测试覆盖所有指令、寄存器、渲染流水线边界条件，自动化运行测试 ROM 并比对输出
- 音频层：生成标准测试波形，比对频域特征与预期值偏差
- UI 层：自动化测试窗口操作、菜单交互、快捷键响应

### 5.2 集成联调流程

1. 第一阶段：核心层自闭环，headless 模式下输出帧到图片，验证画面正确性
2. 第二阶段：接入 GPUI 基础渲染，验证帧上传与显示正常，打通输入控制链路
3. 第三阶段：接入音频系统，验证音画同步，无延迟、无爆音
4. 第四阶段：全功能联调，测试存档、倒带、金手指、调试器全链路

### 5.3 性能基准测试

建立自动化性能测试套件，持续监控单帧模拟耗时、内存占用、启动时间，防止性能退化。

---

## 六、开发里程碑与排期

| 里程碑 | 周期 | 交付物 | 负责人 |
| --- | --- | --- | --- |
| M1 核心层基础 | 2周 | 6502 CPU + 基础 PPU，通过 nestest | 核心开发组 |
| M2 PPU 精度达标 | 2周 | 逐像素 PPU 完成，通过全套 PPU 测试 ROM | 核心开发组 |
| M3 FDS 系统接入 | 1.5周 | FDS 磁碟读取 + 波表音频合成完成 | 核心开发组 |
| M4 GPUI 基础前端 | 2周 | 主窗口、游戏渲染、文件打开、按键映射 | 前端开发组 |
| M5 Shader 滤镜落地 | 1周 | 自定义 Shader 管线 + 4 类基础滤镜 | 前端开发组 |
| M6 全功能联调 | 1.5周 | 存档、倒带、金手指、调试器集成 | 全团队 |
| M7 测试与优化 | 1周 | 性能优化、兼容性测试、Bug 修复 | 测试 + 开发 |

**总周期**：11 周

---

## 七、风险与应对

1. **PPU 边缘案例兼容性风险**：建立测试 ROM 持续集成流水线，每日回归全量测试用例，发现问题快速定位
2. **GPUI 底层 API 变动风险**：锁定 gpui-ce 版本，封装抽象层隔离 API 差异，预留升级适配成本
3. **音频同步爆音风险**：提前搭建音频测试环境，采用环形缓冲 + 动态水位调整，预留 3 轮调优周期
4. **Shader 跨驱动兼容性风险**：覆盖主流显卡厂商（NVIDIA/AMD/Intel/Apple Silicon）测试，提前发现驱动差异

---

## 八、构建与产物规范（生产 DLL / 开发 rlib）

### 8.1 基本约束

1. **生产禁止 rlib 单文件**：不得将全部模块静态链接进单个可执行文件发布。`rsnes-core`、`rsnes-platform`、`rsnes-ui-gpui` 等每个模块必须各自编译为动态库（Windows `.dll`、macOS `.dylib`、Linux `.so`），以启动器 + 模块动态库的形式分发
2. **开发可选 rlib**：本地迭代、单元测试、覆盖率统计可走 rlib 静态链接，换取完整内联、符号可见性与更快的增量编译
3. **产物白名单**：生产包仅允许 `rsnes-emu.exe`（启动器）+ `modules/*.dll` + 资源文件；出现未声明的静态合并产物即判定构建失败

### 8.2 Cargo 配置

每个模块 crate 同时声明两种产物类型：

```toml
[lib]
name = "rsnes_core"
crate-type = ["rlib", "cdylib"]
```

- 开发：`cargo build` / `cargo test` 走 rlib，不加载动态库
- 生产：由 `xtask dist` 统一调度，逐 crate 执行 `cargo rustc --release -p rsnes_core --crate-type cdylib`，只取动态库产物并校验导出符号
- 生产 profile：

```toml
[profile.release]
panic = "abort"
lto = "thin"
codegen-units = 1
strip = "debuginfo"
```

### 8.3 跨 DLL 接口契约

Rust ABI 不稳定，所有跨模块边界一律走 C ABI：

```c
uint32_t     rsnes_module_abi_version(void);
RsnesHandle* rsnes_core_create(const RsnesConfig* cfg);
RsnesStatus  rsnes_core_run_frame(RsnesHandle* h, RsnesFrame* out);
void         rsnes_core_destroy(RsnesHandle* h);
```

1. 禁止跨动态库传递 `String` / `Vec` / `Result` / 泛型 / `dyn` 等 Rust 类型，统一使用 `#[repr(C)]` POD 结构、裸指针与错误码
2. 所有权明确：谁分配谁释放，释放函数必须与分配函数位于同一动态库
3. 导出函数入口设置 panic 边界（生产 `panic = "abort"`，禁止 unwind 跨动态库）
4. 加载时校验 `rsnes_module_abi_version`，不匹配直接拒绝启动并提示版本错误
5. 动态库统一经 `libloading` 加载，文件名携带版本与目标三元组（如 `rsnes_core-0.1.0-x86_64.dll`），支持并行安装与灰度回滚

### 8.4 性能红线保障

跨动态库调用存在间接跳转与寄存器保存开销，因此：

1. 边界只出现在**帧级 / 事件级**（每帧上传帧缓冲、提交音频块、同步键位状态），单帧跨边界调用次数 ≤ 16 次
2. 6502 / PPU / APU 的周期级热路径必须整体位于 `rsnes-core` 动态库内部，禁止将 `ppu.clock()`、`cpu.step()` 暴露为跨库调用
3. rlib 与 dll 两种形态均纳入性能基准，dll 形态单帧耗时劣化不得超过 2%，且必须满足 ≤ 0.3ms 红线

### 8.5 验收标准

1. 生产包产物清单与白名单一致，`dumpbin /exports`（Windows）或 `objdump -T`（Linux/macOS）可查到全部约定符号
2. 删除任一模块动态库后，启动器输出明确错误码并退出，不得静默降级或崩溃
3. 开发 rlib 模式与生产 dll 模式运行同一测试 ROM，帧缓冲逐字节一致（确定性验证）
4. 两种形态均通过 5.3 性能基准，无退化

---