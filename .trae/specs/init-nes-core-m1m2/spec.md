# rsnes-emu 核心层 M1+M2（6502 CPU + 逐像素 PPU）Spec

## Why
rsnes-emu 是一个基于 Rust 的周期级精确 NES 模拟器（详见 dev.md / product.md）。整个项目必须从模拟核心起步：CPU 与 PPU 是所有功能（音频、Mapper、前端、TAS）的基座。本 spec 覆盖里程碑 M1（6502 CPU + 基础 PPU，通过 nestest）与 M2（逐像素 PPU 达标），并以 headless 方式验证画面正确性，为后续 M3（FDS/APU）与 M4（GPUI 前端）打好地基。

## What Changes
- 新建 Cargo workspace，包含三个 crate：`rsnes-core`（模拟核心）、`rsnes-platform`（平台抽象，本期仅骨架）、`rsnes-ui-gpui`（前端，本期仅骨架占位）
- `rsnes-core` crate-type 为 `["rlib", "cdylib"]`，遵循 dev.md 第八章产物规范
- 实现周期级 6502 CPU：全部官方指令 + 非法指令、13 种寻址模式、NMI/IRQ/BRK/RESET 时序、页面边界周期惩罚
- 实现逐像素 2C02 PPU：单周期步进模型、背景/精灵渲染流水线、精灵 0 命中、精灵溢出、精细滚动（v/t/x 寄存器完整时序）、调色板与色彩强调/灰度模式、VBlank/NMI
- 实现 CPU 内存总线（RAM、PPU 寄存器 $2000-$2007、OAM DMA、控制器端口 $4016/$4017 读通量）与 PPU 显存总线（pattern/nametable/palette 镜像规则，按 Mapper 提供 CHR/镜像配置）
- 实现 iNES/NES 2.0 ROM 头解析（.nes 文件）与基础 NROM/UNROM/CNROM Mapper（本期内嵌最小 mapper 集，完整 30+ mapper 留给后续 spec）
- 实现 NROM 级 "run_frame"（CPU 步进 + 3:1 PPU 对齐 + 每帧 89342 PPU 周期），输出 256×240 RGBA8 帧缓冲
- headless 测试工具（`cargo test` + example）：加载测试 ROM 运行 N 帧并输出帧缓冲快照
- **BREAKING**：无（全新项目）

## Impact
- Affected specs: 无既有 spec；本 spec 是后续 M3（APU/FDS）、M4-M5（GPUI 前端）、M6（存档/倒带）spec 的前置
- Affected code: 新建 `Cargo.toml`（workspace）、`crates/rsnes-core/**`、`crates/rsnes-platform/**`（骨架）、`crates/rsnes-ui-gpui/**`（骨架）
- 不做的事（留给后续 spec）：APU 音频、FDS、扩展 Mapper（MMC1/MMC3 等）、GPUI 界面、存档/倒带、金手指、TAS、调试器、xtask dist 动态库分发流程

## ADDED Requirements

### Requirement: Cargo Workspace 骨架
系统 SHALL 建立 workspace，包含 `rsnes-core`、`rsnes-platform`、`rsnes-ui-gpui` 三个 crate；`rsnes-core` 仅依赖 std（本期不引 serde，状态序列化留给后续 spec），并声明 `crate-type = ["rlib", "cdylib"]`；release profile 遵循 dev.md 8.2（panic="abort"、lto="thin"、codegen-units=1）。

#### Scenario: workspace 构建成功
- **WHEN** 在仓库根目录执行 `cargo build`
- **THEN** 三个 crate 全部编译通过，无警告级别的未使用依赖

#### Scenario: 核心 crate 无 UI 依赖
- **WHEN** 检查 `crates/rsnes-core/Cargo.toml`
- **THEN** 依赖列表不含任何 GUI / 系统调用类 crate

### Requirement: 6502 CPU 周期级模拟
系统 SHALL 实现 6502 CPU：全部 151 条官方指令与全部非法 opcode、13 种寻址模式、7 个标志位、页跨界额外周期、NMI/IRQ/BRK/RESET 的完整周期时序；提供 `step() -> u8`（返回该指令消耗的 CPU 周期数）。

#### Scenario: nestest 自动化模式通过
- **WHEN** 加载 nestest.nes 从 $C000 起以自动化模式运行
- **THEN** 执行日志与 nestest.log 逐行（PC、A、X、Y、P、SP、周期数）比对完全一致

#### Scenario: functional test 通过
- **WHEN** 运行 6502_functional_test 二进制（以测试 fixture 形式提供）
- **THEN** PC 稳定停在成功地址，不落入失败循环

### Requirement: 逐像素 PPU
系统 SHALL 实现单周期步进的 2C02 PPU：262×341 帧结构、背景渲染流水线（移位寄存器 + 8 周期取指）、精灵评估/取指/输出流水线、精灵 0 命中（单周期精度）、精灵溢出、v/t/fine_x 完整滚动时序（含 257 与 280-304 的拷贝行为）、调色板（强调位、灰度、background palette hack）、$2007 读缓冲、pre-render 扫描线行为，输出 256×240 RGBA 帧缓冲（预计算 NTSC 调色板查找表）。

#### Scenario: PPU 测试 ROM 通过
- **WHEN** 运行 ppu_vbl_nmi、sprite_hit_tests、sprite_overflow_tests、scroll 相关测试 ROM
- **THEN** 全部通过（以各 ROM 的成功判定为准：状态码/输出文本）

#### Scenario: 帧输出正确
- **WHEN** headless 运行一个 NROM 图形测试 ROM 并导出帧缓冲为 PNG
- **THEN** 画面内容与该 ROM 预期输出一致

### Requirement: 内存总线与 OAM DMA
系统 SHALL 实现 CPU 总线：2KB 内部 RAM 镜像、PPU 寄存器 $2000-$2007（8 字节镜像）、APU/IO 区 $4000-$4017（本期寄存器写入忽略、$4016/$4017 读返回打开总线行为 + 控制器读）、$4020-$FFFF 走 Mapper；实现 OAM DMA（$4014 写入触发 513/514 周期窃取，CPU 与 PPU 同步停摆）。

#### Scenario: DMA 周期窃取精确
- **WHEN** 运行 dma 相关时序测试
- **THEN** CPU 周期计数与硬件预期一致（513/514 周期）

### Requirement: ROM 解析与基础 Mapper
系统 SHALL 实现 iNES/NES 2.0 头解析（PRG/CHR 大小、镜像方式、电池标志）与 Mapper 0（NROM）、Mapper 2（UxROM）、Mapper 3（CNROM），采用枚举静态分发；显存镜像（水平/垂直/四屏）按头或 mapper 决定。

#### Scenario: 加载标准 iNES ROM
- **WHEN** 加载 NROM 的 .nes 文件
- **THEN** PRG 按镜像规则映射 $8000-$FFFF，CHR 映射 pattern 表，程序可正常执行

### Requirement: 帧驱动与确定性
系统 SHALL 提供 `run_frame()`：每帧执行 89342 个 PPU 周期（约 29780.5 CPU 周期取整策略在实现中固定并注释），CPU:PPU 严格 1:3 步进；同输入同初始状态多次运行输出逐字节一致的帧缓冲（确定性）。

#### Scenario: 确定性验证
- **WHEN** 同一 ROM、同一控制器输入序列运行两遍
- **THEN** 每帧帧缓冲逐字节一致

### Requirement: 控制器抽象
系统 SHALL 提供标准手柄（A/B/Select/Start/↑↓←→）移位寄存器读取（$4016/$4017 连读行为），输入状态由外部注入。

#### Scenario: 按键读取
- **WHEN** 注入某按键按下状态后连续读取 $4016 8 次
- **THEN** 返回位序符合 NES 硬件约定（A,B,Select,Start,Up,Down,Left,Right）

## 非目标（后续 spec）
- APU/FDS 音频、GPUI 前端、30+ 扩展 Mapper、存档/倒带、调试器、xtask dist 生产构建流水线
