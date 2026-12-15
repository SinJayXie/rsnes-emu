# Tasks

- [x] Task 1: 建立 Cargo workspace 骨架
  - [x] 1.1 根 `Cargo.toml`（workspace members、release profile：panic=abort / lto=thin / codegen-units=1）
  - [x] 1.2 `crates/rsnes-core`（lib name `rsnes_core`，crate-type `["rlib","cdylib"]`，仅 std 依赖）
  - [x] 1.3 `crates/rsnes-platform` 与 `crates/rsnes-ui-gpui` 最小骨架（空 lib，本期不实现功能）
  - [x] 1.4 `cargo build` 三 crate 全部通过
- [x] Task 2: ROM 解析与内存总线
  - [x] 2.1 iNES/NES 2.0 头解析（magic、PRG/CHR 大小、镜像、电池、NES2.0 扩展），带单元测试
  - [x] 2.2 Mapper trait + 枚举静态分发：Mapper 0 (NROM)、2 (UxROM)、3 (CNROM)，cpu_read/cpu_write、ppu_read/ppu_write、镜像配置
  - [x] 2.3 CPU 总线：2KB RAM 镜像、PPU 寄存器区镜像、$4014 OAM DMA（513/514 周期窃取）、$4016/$4017 控制器读、开放总线行为
  - [x] 2.4 PPU 总线：VRAM 2KB 镜像规则（水平/垂直/四屏）、palette RAM 镜像与 $3F00 hack
- [x] Task 3: 6502 CPU 核心
  - [x] 3.1 CPU 结构体、寄存器、标志位、reset 时序
  - [x] 3.2 全部官方指令 + 13 种寻址模式（含页跨界周期）
  - [x] 3.3 非法 opcode 全集
  - [x] 3.4 中断：NMI（边沿检测、VBlank 向量）、IRQ、BRK、中断延迟周期
  - [x] 3.5 nestest 自动化模式验证（fixture 读取 nestest.log 逐行比对 PC/A/X/Y/P/SP/cycle）
- [x] Task 4: 逐像素 PPU 核心
  - [x] 4.1 帧结构主循环（262×341、可见/post/vblank/pre-render 分发）、寄存器 $2000-$2007 完整行为（含 $2007 缓冲、$2002 读清除、loopy v/t/x）
  - [x] 4.2 背景流水线：8 周期取指、4 移位寄存器、fine_x 像素输出、257/280-304 拷贝
  - [x] 4.3 精灵流水线：OAM 评估（257-320）、8 精灵限制与 overflow 标志（含硬件 bug 行为可选简化并注释）、图案预取、X 计数器输出、优先级、精灵 0 命中单周期判定
  - [x] 4.4 调色板合成：预计算 NTSC RGB 查找表、强调位/灰度、背景色 hack、帧缓冲输出
- [x] Task 5: 帧驱动集成与控制器
  - [x] 5.1 `run_frame()`：CPU/PPU 1:3 步进、固定每帧 PPU 周期数、NMI 注入 CPU
  - [x] 5.2 控制器移位寄存器（$4016/$4017 连读）
  - [x] 5.3 确定性测试：同 ROM 同输入两遍运行帧缓冲逐字节一致
- [x] Task 6: headless 验证工具与测试 ROM 回归
  - [x] 6.1 example/test harness：加载 .nes 运行 N 帧、帧缓冲导出 PNG（仅 dev-dependencies 引 image 之类的编码库，核心不依赖）
  - [x] 6.2 集成测试：nestest、6502_functional_test、ppu_vbl_nmi、sprite_hit、sprite_overflow、scroll 测试 ROM（ROM 文件不入库，用环境变量/ignored test 约定路径，缺 ROM 时 skip）
  - [x] 6.3 基础性能基准（单帧耗时打印，验证远低于 0.3ms 量级）

# Task Dependencies
- Task 2 依赖 Task 1
- Task 3 依赖 Task 2.1-2.3（总线可用）
- Task 4 依赖 Task 2（PPU 总线）与 Task 3（寄存器写入来自 CPU 侧联调）
- Task 5 依赖 Task 3、Task 4
- Task 6 依赖 Task 5；其中 6.3 依赖 6.1
- Task 3 与 Task 4 的子任务在各自依赖就绪后可并行推进
