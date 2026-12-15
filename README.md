# rsnes-emu

使用 Rust 从零实现的 NES / Famicom 模拟器，采用三层架构：纯 `std` 模拟核心、平台抽象层与 GPUI 原生桌面前端。提供 ROM 浏览器、双人键盘映射、即时存档、电池存档、截图和 FDS 磁碟系统支持。

## 特性

- **模拟核心**：6502 CPU、2C02 PPU（逐像素渲染）和 2A03 APU（方波 ×2、三角波、噪声、DPCM 五声道）。
- **ROM 支持**：iNES 与 NES 2.0 格式；当前支持 Mapper 0（NROM）、Mapper 2（UxROM）、Mapper 3（CNROM），以及 Famicom Disk System（FDS）。
- **桌面前端**：GPUI 0.2 深色界面，启动页扫描 `rom/` 目录，支持列表/网格、搜索、排序、收藏与最近游玩；模拟器运行在独立 worker 线程。
- **音频**：cpal 输出 + SPSC 环形缓冲，按音频水位对齐帧节拍；设置中可调节音量。
- **存档**：10 个即时存档槽；带电池标志的卡带在换 ROM / 退出时写入 `.sav`。
- **实用工具**：暂停菜单、复位、按住 `Tab` 快进、`F12` PNG 截图、全屏、视频缩放模式和按键重映射。

## 环境要求

- 支持 Rust 2024 edition 的工具链（Rust 1.85 或更高版本）；仓库提供 `Cargo.lock`。
- 具备窗口与音频输出的桌面环境。核心层可在无 UI 环境下独立编译和测试。
- 游戏 ROM 由用户自行提供，仓库不分发 ROM。FDS 磁碟镜像还需要 8 KB 的 `Disksys.rom` BIOS。

## 构建与运行

在仓库根目录执行（配置、`rom/`、`recent.json` 均按当前工作目录解析）：

```bash
# 启动 ROM 浏览器
cargo run --release -p rsnes-ui-gpui --bin rsnes-emu

# 启动时直接加载指定 ROM
cargo run --release -p rsnes-ui-gpui --bin rsnes-emu -- rom/1943.nes
```

将 `.nes` / `.fds` 文件放入 `rom/` 后，启动页会自动扫描；也可通过 `Ctrl+O` 或工具栏打开任意路径。播放 FDS 时，将 `Disksys.rom`（或 `disksys.rom`）放在磁碟镜像同目录、可执行文件目录或工作目录；模拟器会依次查找。

开发构建可去掉 `--release`：

```bash
cargo run -p rsnes-ui-gpui --bin rsnes-emu
```

## 默认按键

| 功能 | P1 | P2 |
| --- | --- | --- |
| 方向 | `↑` `↓` `←` `→` | `I` `J` `K` `L` |
| A / B | `Z` / `X` | `N` / `M` |
| Start / Select | `Enter` / `Shift` | `O` / `P` |

全局快捷键：

| 快捷键 | 功能 |
| --- | --- |
| `Esc` | 暂停 / 继续；依次关闭存档弹窗、右键菜单、设置 |
| `Ctrl+O` | 打开 ROM |
| `Ctrl+Q` | 退出 |
| `Ctrl+F` | 搜索 ROM |
| `Ctrl+R` | 复位（保留 RAM） |
| `F5` / `F8` | 存入 / 读取当前存档槽 |
| `F6` / `F7` | 上一个 / 下一个存档槽（共 10 个） |
| `Tab` | 按住快进（约 3 倍帧速率） |
| `F12` | 截图 |
| `F11` | 切换全屏 |

P1 / P2 手柄按键可在「偏好设置」中重新绑定，配置写入 `config.json`。

## 配置与生成的文件

- `config.json`：`volume`（0–100）、`fit`（`contain` / `fill` / `integer`）、`p1_*` 与 `p2_*` 按键映射。字段缺失时自动回退默认值；两名玩家的键冲突时 P2 恢复默认映射。
- `recent.json` / `favorites.json`：最近游玩（最多 10 条）与收藏记录。
- `<rom>.sav`：带电池标志卡带的 PRG RAM，换 ROM 或退出时写盘、加载时回填。
- `<rom>.state1` … `<rom>.state10`：即时存档，带 ROM 校验，切换不同 ROM 的存档会被拒绝。
- `<rom>_YYYYMMDD_HHMMSS.png`：截图，保存在 ROM 同目录。

## 测试

```bash
# 全部单元与集成测试（外部测试 ROM 缺失时相应用例会跳过）
cargo test --workspace

# 单帧性能基准，打印 N=300 的平均耗时
cargo test -p rsnes-core --release --test bench_frame

# headless：加载 ROM 跑 N 帧，可选导出 PNG 帧与 WAV 音频
cargo run --release -p rsnes-core --example headless -- rom/1943.nes 180 out.png out.wav
```

可选的官方测试 ROM 对拍（PowerShell 示例）：

```powershell
$env:NESTEST_ROM = "path\to\nestest.nes"
$env:NESTEST_LOG = "path\to\nestest.log"
cargo test -p rsnes-core --test nestest_test

$env:RSNES_ROM_DIR = "path\to\test-roms"
cargo test -p rsnes-core --test rom_regression
```

`rom_regression` 会在指定目录递归查找 `nestest`、Klaus `6502_functional_test` 和 blargg PPU 测试 ROM；未设置目录或找不到 ROM 时只打印跳过说明。

## 项目结构

```text
crates/
├── rsnes-core/       # 纯 std 模拟核心：CPU / PPU / APU / 总线 / 卡带 / FDS / 存档序列化
├── rsnes-platform/   # 平台抽象：cpal 音频输出
└── rsnes-ui-gpui/    # GPUI 前端：窗口、ROM 浏览器、模拟器 worker、输入与配置
```

`headless` example 可在无窗口情况下运行核心并导出帧缓冲和音频，适合回归验证与调试。核心 crate 还提供 `apu_trace`、`fds_trace`、`pc_trace` 三个临时追踪 feature。

## 当前范围与限制

- 卡带仅实现 Mapper 0 / 2 / 3 与 FDS；其他 mapper 会在加载时报错（游戏库中标为「无法识别」）。
- FDS 换盘 UI、倒带、金手指、TAS、调试器和 GPU Shader 滤镜尚未实现；USB / 蓝牙手柄（gilrs）尚未接入。
- FDS 磁碟状态不纳入即时存档快照。
- 建议从仓库根目录启动程序，否则 `rom/`、`config.json` 等相对路径会指向其他位置。

更详细的产品规格、开发规范和进度记录分别见 `product.md`、`dev.md` 和 `task.md`。
