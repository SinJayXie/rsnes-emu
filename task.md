# rsnes-emu 任务清单

> 除 FDS（暂缓）外，按依赖链排序。完成一项勾一项。
> 基线：M1-M4 已完成（CPU/PPU/APU/窗口/音频），release 单帧 0.939ms。

## T1 存档基础设施（save state）— core ✅
- [x] `Nes::save_state() -> Vec<u8>` / `Nes::load_state(&[u8])`：手写序列化（savestate.rs 读写器，不引 serde）
  - CPU：寄存器 + cycle_total + nmi/irq 线状态（cpu.rs save_state/load_state）
  - PPU：全部寄存器/loopy/OAM/流水线/VRAM/palette/时序（ppu.rs + ppu_bus.rs）；帧缓冲不存档
  - APU：五声道 + 帧计数器 + 分频器/低通状态（apu.rs）；输出环形缓冲不存档
  - 卡带：mapper bank + PRG-RAM + CHR RAM（mapper.rs trait 方法）；FDS 留空 stub
  - 手柄状态（bus.rs Controller）
  - `RSNES\x01` 魔数 + ROM 指纹（PRG/CHR 长度 + CRC32），load 失败返回 Err 不破坏现场
- [x] 测试：save_load_state_determinism（存→跑 5 帧→读→跑 5 帧→哈希逐帧一致）
- [x] 载入 ROM 后 load_state 校验 ROM 匹配（load_state_rejects_mismatch：坏魔数/截断/异 ROM 全拒）
- 顺手修：CartData::prg_read 对 $4020-$5FFF 误入区 wrapping 折叠防 panic

## T2 存档槽 + 电池存档 — platform/UI ✅
- [x] PRG-RAM 持久化：退出/换 ROM 时写 `<rom>.sav`，载入时回填（battery 标志才做；Mapper trait 加 battery_ram/set_battery_ram，CartData 存 battery 标志）
- [x] 快捷键：F5 存 / F8 读 / F6/F7 换槽，槽位存 `<rom>.stateN`（N=1..10，EmuCommand::SaveState/LoadState 在 worker 内执行）
- [x] 屏幕角标提示「已存槽 3」「读档失败」「槽 N 无存档」（Shared.badge + poll_frames 2 秒超时，左下角显示）
- [x] UI 存档槽面板（侧栏内：◀ 槽 N/10 ▶ + 存档/读档按钮）

## T3 模拟器小功能 — core/UI ✅
- [x] `Nes::reset()`：CPU/PPU/APU 重置，卡带 mapper 保留、PRG-RAM 保留（硬件 reset 语义）；Ctrl+R
- [x] 快进：按住 Tab 每秒 3 倍帧（worker 循环一次跑 3 帧再交音频）
- [x] 截图：F12 写 PNG（PNG 编码提到 rsnes-core::png 公共模块，headless 同步复用；`<rom名>_YYYYMMDD_HHMMSS.png` 时间戳防覆盖）
- [x] 全屏：F11（gpui `window.toggle_fullscreen()`）

## T4 ROM 浏览器（启动页）
- [x] 启动时无 ROM → 显示 rom/ 目录列表（.nes/.fds 扫描 + 大小 + mapper 名）
- [x] 回车/双击加载；最近玩过记录（`recent.json`，最多 10 条）
- [x] 游戏中 Esc 暂停菜单：继续 / 重置 / 存读档 / 返回列表

## T5 设置界面
- [x] 音量滑条（APU 输出乘系数，core 加 `set_volume`）
- [x] 按键映射：UI 列表 + 「按任意键」捕获，配置存 `config.json`（P1/P2）
- [x] 视频选项：整数倍缩放 / 拉伸模式（object_fit 切换）
- [x] 暂停菜单挂设置入口

## T6 性能优化（M7）
- [ ] 现状剖析：0.939ms/帧定位热点（PPU 逐像素大概率占大头）
- [ ] 目标：< 0.3ms/帧（3.3GHz 单核余量）
- [ ] 手段候选：PPU 渲染按 tile 批处理、避免每帧重建 RenderImage（脏检查）、DMC/噪声查表

## T7 手柄（gilrs）
- [ ] rsnes-platform 接 gilrs，映射到 Button
- [ ] UI 显示连接状态

## 暂缓
- FDS ERR.20 / FDS 换盘 UI（用户明确暂缓）
- Shader 滤镜（M5）、倒带、金手指、TAS、调试器
