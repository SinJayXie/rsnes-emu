//! 模拟器 worker 线程：`Nes` 含 `Rc<RefCell>` 不可跨线程移动，
//! 因此在 worker 线程内创建并终生持有；UI 只传 ROM 字节、收帧数据。
//!
//! 音频：worker 线程内打开 cpal 输出流（`AudioBackend`），每帧后把 APU
//! 混合样本推入 SPSC 环形缓冲；帧节拍用「音频水位 + 基准帧时」混合策略：
//! 水位过低（追音频）时立即跑下一帧，水位正常时按 60.0988Hz 睡眠对齐。

use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rsnes_core::{Button, Nes};
use rsnes_platform::{AudioBackend, AudioSink};

/// 单帧字节数：256×240 RGBA8。
pub const FRAME_BYTES: usize = 256 * 240 * 4;

/// 原始 FDS 镜像的特征串（磁盘信息块头）。
const FDS_MAGIC: &[u8] = b"*NINTENDO-HVC*";

/// UI → worker 命令。
pub enum EmuCommand {
    /// 在 worker 线程内加载 ROM（字节流 Send，绕过 Nes 的 !Send 限制）。
    /// `path` 用于 FDS 加载时在 ROM 同目录查找 Disksys.rom BIOS，
    /// 以及电池存档 `<rom>.sav` / 快照 `<rom>.stateN` 的落盘位置。
    LoadRom { data: Vec<u8>, path: Option<PathBuf> },
    /// 注入手柄按键（player: 0/1）。
    SetButton(u8, Button, bool),
    Pause(bool),
    /// 存状态快照到槽位（1..=10），写 `<rom>.stateN`。
    SaveState { slot: u8 },
    /// 从槽位读状态快照。
    LoadState { slot: u8 },
    /// 整机硬件 reset（RAM 不清零）。
    Reset,
    /// 快进开关（按住 Tab 生效，松开关闭）。
    FastForward(bool),
    /// 把当前帧写为 PNG 截图（ROM 同目录，带时间戳）。
    TakeScreenshot,
    /// 卸载当前 ROM（落盘电池存档），回到 ROM 列表。
    UnloadRom,
    /// 设置音量（0.0-1.0，加载 ROM 后依旧生效）。
    SetVolume(f32),
    Quit,
}

/// 存档槽位范围（1..=10）。
pub const SLOT_COUNT: u8 = 10;

/// UI ↔ worker 共享状态（UI 只读，worker 写）。
pub struct Shared {
    /// 最近一帧 RGBA8，`dirty` 时有效。
    pub frame: Vec<u8>,
    pub dirty: bool,
    pub has_rom: bool,
    pub error: Option<String>,
    /// 屏幕角标提示（文字 + 出现时刻），UI 显示 2 秒后隐藏。
    pub badge: Option<(String, Instant)>,
}

impl Shared {
    fn new() -> Self {
        Self { frame: vec![0; FRAME_BYTES], dirty: false, has_rom: false, error: None, badge: None }
    }

    /// 设置角标提示（UI 与 worker 均可写）。
    pub fn set_badge(&mut self, text: impl Into<String>) {
        self.badge = Some((text.into(), Instant::now()));
    }
}

/// UI 侧持有的 worker 控制句柄。
pub struct EmuWorker {
    pub tx: Sender<EmuCommand>,
    pub shared: Arc<Mutex<Shared>>,
}

/// 启动 worker 线程（16MB 栈，debug 下 PPU 帧缓冲大数组需要，与 headless 一致）。
pub fn spawn_emu() -> EmuWorker {
    let (tx, rx) = mpsc::channel();
    let shared = Arc::new(Mutex::new(Shared::new()));
    let sh = shared.clone();
    let handle = std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .name("rsnes-emu-worker".into())
        .spawn(move || run_worker(rx, sh))
        .expect("spawn emu worker");
    let _ = handle; // 不 join，随进程退出
    EmuWorker { tx, shared }
}

fn run_worker(rx: Receiver<EmuCommand>, shared: Arc<Mutex<Shared>>) {
    let mut nes: Option<Nes> = None;
    let mut cur_rom_path: Option<PathBuf> = None;
    let mut paused = false;
    let mut fast_forward = false;
    let mut volume = 1.0f32;
    // 音频后端在本线程打开（Stream 不可跨线程移动，且生命周期随线程）。
    let audio: Option<(AudioBackend, AudioSink)> = match AudioBackend::open() {
        Ok(b) => {
            let sink = b.sink();
            Some((b, sink))
        }
        Err(e) => {
            eprintln!("音频输出不可用（静默运行）: {e}");
            None
        }
    };
    let frame_time = Duration::from_nanos(16_641_837); // 60.0988 Hz

    loop {
        // 无 ROM：阻塞等第一条命令。
        if nes.is_none() {
            match rx.recv() {
                Ok(EmuCommand::LoadRom { data, path }) => {
                    try_load(&data, path, &shared, &mut nes, &mut cur_rom_path, &audio, volume)
                }
                Ok(EmuCommand::Quit) | Err(_) => {
                    save_battery(&nes, &cur_rom_path);
                    break;
                }
                Ok(_) => {}
            }
        }

        // 清空待处理命令。
        let mut quit = false;
        loop {
            match rx.try_recv() {
                Ok(EmuCommand::LoadRom { data, path }) => {
                    try_load(&data, path, &shared, &mut nes, &mut cur_rom_path, &audio, volume)
                }
                Ok(EmuCommand::SetButton(player, b, p)) => {
                    if let Some(n) = &mut nes {
                        n.set_button(player, b, p);
                    }
                }
                Ok(EmuCommand::Pause(v)) => paused = v,
                Ok(EmuCommand::Reset) => {
                    if let Some(n) = &mut nes {
                        n.reset();
                        shared.lock().expect("shared poisoned").set_badge("已复位");
                    }
                }
                Ok(EmuCommand::FastForward(v)) => fast_forward = v,
                Ok(EmuCommand::SetVolume(v)) => {
                    volume = v;
                    if let Some(n) = &mut nes {
                        n.set_volume(v);
                    }
                }
                Ok(EmuCommand::TakeScreenshot) => do_screenshot(&nes, &cur_rom_path, &shared),
                Ok(EmuCommand::SaveState { slot }) => do_save_state(&mut nes, &cur_rom_path, slot, &shared),
                Ok(EmuCommand::LoadState { slot }) => do_load_state(&mut nes, &cur_rom_path, slot, &shared),
                Ok(EmuCommand::UnloadRom) => {
                    save_battery(&nes, &cur_rom_path);
                    nes = None;
                    cur_rom_path = None;
                    let mut s = shared.lock().expect("shared poisoned");
                    s.has_rom = false;
                    s.error = None;
                    s.set_badge("已返回列表");
                }
                Ok(EmuCommand::Quit) => {
                    quit = true;
                    break;
                }
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return,
            }
        }
        if quit {
            save_battery(&nes, &cur_rom_path);
            break;
        }

        // 有 ROM 且未暂停：跑帧，音频水位驱动节拍；快进时每轮连跑 3 帧。
        match (&mut nes, paused) {
            (Some(n), false) => {
                let start = Instant::now();
                let frames = if fast_forward { 3 } else { 1 };
                for _ in 0..frames {
                    let frame = n.run_frame();
                    {
                        let mut s = shared.lock().expect("shared poisoned");
                        s.frame.copy_from_slice(frame);
                        s.dirty = true;
                    }
                    // 排空 APU 输出样本到音频后端。
                    let mut buf = [0f32; 1024];
                    if let Some((_, sink)) = &audio {
                        while n.take_audio_samples(&mut buf) > 0 {
                            sink.push(&buf);
                        }
                    }
                }
                // 音频水位节拍：缓冲过满（跑太快）多睡，过低（落后）不睡。
                if let Some((backend, _)) = &audio {
                    let fill = backend.fill_ratio();
                    if fill > 0.30 {
                        std::thread::sleep(Duration::from_millis(2));
                    }
                }
                if let Some(remaining) = frame_time
                    .checked_mul(frames as u32)
                    .and_then(|t| t.checked_sub(start.elapsed()))
                {
                    // 音频驱动节拍：缓冲快耗尽时不睡，立即跑下一帧补样本。
                    let starving = audio
                        .as_ref()
                        .map(|(backend, _)| backend.fill_ratio() < 0.05)
                        .unwrap_or(false);
                    if !starving {
                        std::thread::sleep(remaining);
                    }
                }
            }
            _ => std::thread::sleep(Duration::from_millis(10)),
        }
    }
}

/// 判断是否原始 FDS 镜像（offset 2 起为 "*NINTENDO-HVC*"）。
pub fn looks_like_fds(data: &[u8]) -> bool {
    data.len() >= 15 && &data[1..15] == FDS_MAGIC
}

/// 在 ROM 同目录 / exe 目录 / 工作目录查找 FDS BIOS（Disksys.rom）。
fn find_fds_bios(rom_path: Option<&PathBuf>) -> Option<Vec<u8>> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Some(p) = rom_path {
        if let Some(dir) = p.parent() {
            candidates.push(dir.join("Disksys.rom"));
            candidates.push(dir.join("disksys.rom"));
        }
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("Disksys.rom"));
            candidates.push(dir.join("disksys.rom"));
        }
    }
    candidates.push(PathBuf::from("Disksys.rom"));
    candidates.push(PathBuf::from("disksys.rom"));
    for c in candidates {
        if let Ok(bytes) = std::fs::read(&c) {
            if bytes.len() == 8192 {
                return Some(bytes);
            }
        }
    }
    None
}

/// 电池存档路径：`<rom>.sav`（扩展名替换）。
fn battery_path(rom: &std::path::Path) -> PathBuf {
    rom.with_extension("sav")
}

/// 状态快照路径：`<rom>.stateN`（扩展名替换）。
fn state_path(rom: &std::path::Path, slot: u8) -> PathBuf {
    rom.with_extension(format!("state{slot}"))
}

/// 退出/换 ROM 前把当前卡带的电池 PRG RAM 写盘（仅 battery 标志的卡带）。
fn save_battery(nes: &Option<Nes>, rom_path: &Option<PathBuf>) {
    if let (Some(n), Some(p)) = (nes, rom_path) {
        if let Some(ram) = n.battery_ram() {
            let _ = std::fs::write(battery_path(p), &ram);
        }
    }
}

/// 存状态快照到槽位。
fn do_save_state(
    nes: &mut Option<Nes>,
    rom_path: &Option<PathBuf>,
    slot: u8,
    shared: &Mutex<Shared>,
) {
    if let (Some(n), Some(p)) = (nes, rom_path) {
        let bytes = n.save_state();
        match std::fs::write(state_path(p, slot), &bytes) {
            Ok(_) => shared.lock().expect("shared poisoned").set_badge(format!("已存槽 {slot}")),
            Err(e) => shared.lock().expect("shared poisoned").set_badge(format!("存档失败: {e}")),
        }
    }
}

/// 从槽位读状态快照。
fn do_load_state(
    nes: &mut Option<Nes>,
    rom_path: &Option<PathBuf>,
    slot: u8,
    shared: &Mutex<Shared>,
) {
    if let (Some(n), Some(p)) = (nes, rom_path) {
        match std::fs::read(state_path(p, slot)) {
            Ok(bytes) => match n.load_state(&bytes) {
                Ok(_) => shared.lock().expect("shared poisoned").set_badge(format!("已读槽 {slot}")),
                Err(e) => shared.lock().expect("shared poisoned").set_badge(format!("读档失败: {e}")),
            },
            Err(_) => shared.lock().expect("shared poisoned").set_badge(format!("槽 {slot} 无存档")),
        }
    }
}

fn try_load(
    bytes: &[u8],
    path: Option<PathBuf>,
    shared: &Mutex<Shared>,
    nes: &mut Option<Nes>,
    cur_rom_path: &mut Option<PathBuf>,
    audio: &Option<(AudioBackend, AudioSink)>,
    volume: f32,
) {
    // 换 ROM 前落盘旧卡带电池存档。
    save_battery(nes, cur_rom_path);
    let result = if looks_like_fds(bytes) {
        match find_fds_bios(path.as_ref()) {
            Some(bios) => Nes::load_fds(bytes, &bios).map_err(|e| e.to_string()),
            None => Err("FDS 磁碟镜像需要 Disksys.rom BIOS（8KB），请放到 ROM 同目录".into()),
        }
    } else {
        Nes::load_rom(bytes).map_err(|e| e.to_string())
    };
    match result {
        Ok(mut n) => {
            // battery 标志的卡带回填 <rom>.sav（无文件或非电池卡带静默跳过）。
            if let Some(p) = &path {
                if let Ok(data) = std::fs::read(battery_path(p)) {
                    let _ = n.set_battery_ram(&data);
                }
            }
            if let Some((backend, _)) = audio {
                n.set_audio_output_rate(backend.output_rate);
            }
            n.set_volume(volume);
            *nes = Some(n);
            *cur_rom_path = path;
            let mut s = shared.lock().expect("shared poisoned");
            s.has_rom = true;
            s.error = None;
        }
        Err(e) => {
            let mut s = shared.lock().expect("shared poisoned");
            s.error = Some(e);
        }
    }
}

/// 截图：当前帧写 `<rom名>_YYYYMMDD_HHMMSS.png`（ROM 同目录，时间戳防覆盖）。
fn do_screenshot(nes: &Option<Nes>, rom_path: &Option<PathBuf>, shared: &Mutex<Shared>) {
    let (Some(_), Some(p)) = (nes, rom_path) else { return };
    let frame = {
        let s = shared.lock().expect("shared poisoned");
        if !s.has_rom {
            return;
        }
        s.frame.clone()
    };
    let stem = p.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_else(|| "screenshot".into());
    let path = p.with_file_name(format!("{}_{}.png", stem, timestamp_name()));
    match rsnes_core::png::write_png(&path, &frame, 256, 240) {
        Ok(_) => shared.lock().expect("shared poisoned").set_badge(format!("已截图 {}", path.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default())),
        Err(e) => shared.lock().expect("shared poisoned").set_badge(format!("截图失败: {e}")),
    }
}

/// 当前本地时间（UTC+8）文件名时间戳：`YYYYMMDD_HHMMSS`。
fn timestamp_name() -> String {
    use std::time::{SystemTime, UNIX_EPOCH};
    let secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
        + 8 * 3600; // 上海时区
    let days = secs.div_euclid(86400);
    let rem = secs.rem_euclid(86400);
    let (h, m, s) = (rem / 3600, rem % 3600 / 60, rem % 60);
    // Howard Hinnant civil-from-days 算法。
    let z = days + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z.rem_euclid(146_097);
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let mth = if mp < 10 { mp + 3 } else { mp - 9 };
    let y = if mth <= 2 { yoe + era * 400 + 1 } else { yoe + era * 400 };
    format!("{y:04}{mth:02}{d:02}_{h:02}{m:02}{s:02}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_bytes_matches_core() {
        assert_eq!(FRAME_BYTES, 245_760);
    }

    #[test]
    fn fds_detection() {
        // iNES 头不是 FDS。
        let mut ines = vec![0u8; 32];
        ines[0..4].copy_from_slice(b"NES\x1a");
        assert!(!looks_like_fds(&ines));
        // 原始 FDS：offset 1 起 "*NINTENDO-HVC*"（与真实磁盘信息块一致）。
        let mut fds = vec![0x01u8];
        fds.extend_from_slice(FDS_MAGIC);
        fds.extend_from_slice(&[0u8; 16]);
        assert!(looks_like_fds(&fds));
    }

    #[test]
    fn save_paths() {
        use std::path::Path;
        let rom = Path::new("roms/game.nes");
        assert_eq!(battery_path(rom), Path::new("roms/game.sav"));
        assert_eq!(state_path(rom, 3), Path::new("roms/game.state3"));
        assert_eq!(state_path(rom, 10), Path::new("roms/game.state10"));
    }
}
