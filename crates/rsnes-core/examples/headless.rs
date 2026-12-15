//! headless harness：加载 iNES ROM 或 FDS 磁碟镜像跑 N 帧，把最终帧缓冲导出为 PNG。
//!
//! 用法：
//! ```text
//! cargo run --release -p rsnes-core --example headless -- <rom|fds> [frames] [out.png] [out.wav]
//! ```
//!
//! FDS 镜像按 offset 2 的 "*NINTENDO-HVC*" 识别，BIOS（Disksys.rom）
//! 从 ROM 同目录、exe 目录或工作目录查找。
//!
//! PNG 编码用核心 crate 的 [`rsnes_core::png::write_png`]（手写 stored block）；
//! WAV 编码在本文件内手写实现。

use rsnes_core::nes::Nes;

fn main() {
    // Windows 主线程默认栈仅 1MB：debug 构建下 load_rom / run_frame 的
    // PPU 帧缓冲大数组临时值（~240KB，多层嵌套）会栈溢出，故放到
    // 16MB 栈的子线程中执行（单测无此问题，libtest 线程栈较大）。
    let worker = std::thread::Builder::new()
        .stack_size(16 * 1024 * 1024)
        .spawn(run)
        .expect("spawn worker thread");
    if worker.join().is_err() {
        std::process::exit(101);
    }
}

fn run() {
    let args: Vec<String> = std::env::args().collect();
    if args.len() < 2 {
        eprintln!("用法: headless <rom|fds> [frames] [out.png] [out.wav]");
        std::process::exit(1);
    }
    let rom_path = args[1].clone();
    let rom = std::fs::read(&rom_path)
        .unwrap_or_else(|e| { eprintln!("读取 ROM 失败: {e}"); std::process::exit(1); });
    let frames: u32 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(60);
    let out = args.get(3);
    let wav_out = args.get(4);
    // 可选第 5 参：按 Start 的帧号（如 "300"），持续 5 帧，用于交互路径调试。
    let start_at: Option<u32> = args.get(5).and_then(|s| s.parse().ok());
    // 可选第 6 参：JSR 追踪帧窗口 "start:end"（pc_trace feature），写 tmp_jsr.txt。
    #[cfg_attr(not(feature = "pc_trace"), allow(unused))]
    let jsr_window: Option<(u32, u32)> = args.get(6).and_then(|s| {
        let t: Vec<u32> = s.split(':').filter_map(|x| x.parse().ok()).collect();
        (t.len() == 2).then(|| (t[0], t[1]))
    });

    // FDS：offset 2 起 "*NINTENDO-HVC*"；否则按 iNES 解析。
    let is_fds = rom.len() >= 15 && &rom[1..15] == b"*NINTENDO-HVC*";
    let mut nes = if is_fds {
        let bios = find_bios(&rom_path)
            .unwrap_or_else(|| { eprintln!("未找到 Disksys.rom BIOS（8KB）"); std::process::exit(1); });
        Nes::load_fds(&rom, &bios)
            .unwrap_or_else(|e| { eprintln!("加载 FDS 失败: {e:?}"); std::process::exit(1); })
    } else {
        Nes::load_rom(&rom)
            .unwrap_or_else(|e| { eprintln!("加载 ROM 失败: {e:?}"); std::process::exit(1); })
    };
    nes.set_audio_output_rate(44100.0);

    let mut buf = vec![0u8; 256 * 240 * 4];
    let mut wav: Vec<f32> = Vec::new();
    let mut chunk = [0f32; 1024];
    for i in 0..frames {
        // 调试用：在指定帧按 Start 5 帧（真实按键时序）。
        if let Some(f) = start_at {
            let pressed = i >= f && i < f + 5;
            nes.set_button(0, rsnes_core::bus::Button::Start, pressed);
        }
        // 调试用：JSR / 声音队列写追踪窗口。
        #[cfg(feature = "pc_trace")]
        if let Some((s, e)) = jsr_window {
            if i == s {
                nes.dbg_cpu().jsr_log = Some(Vec::new());
                nes.dbg_cpu().bus.dbg_snd_queue_log = Some(Vec::new());
            }
            if i == e {
                let log = nes.dbg_cpu().jsr_log.take();
                if let Some(log) = log {
                    let text: String = log
                        .iter()
                        .map(|(c, pc, t)| format!("{c} {pc:04X} -> {t:04X}\n"))
                        .collect();
                    std::fs::write("tmp_jsr.txt", text).ok();
                    println!("JSR 追踪 {} 条 -> tmp_jsr.txt", log.len());
                }
                let qlog = nes.dbg_cpu().bus.dbg_snd_queue_log.take();
                if let Some(qlog) = qlog {
                    let text: String = qlog
                        .iter()
                        .map(|(a, v)| format!("{a:04X} = {v:02X}\n"))
                        .collect();
                    std::fs::write("tmp_q.txt", text).ok();
                    println!("声音队列写 {} 条 -> tmp_q.txt", qlog.len());
                }
            }
        }
        buf.copy_from_slice(nes.run_frame());
        if wav_out.is_some() {
            let mut n = nes.take_audio_samples(&mut chunk);
            while n > 0 {
                wav.extend_from_slice(&chunk[..n]);
                n = nes.take_audio_samples(&mut chunk);
            }
        }
        if is_fds && i % 300 == 0 {
            println!("frame {i}…");
        }
    }
    println!("已运行 {frames} 帧");
    if std::env::var_os("RSNES_DBG_PAL").is_some() {
        println!("palette: {:02X?}", nes.dbg_palette());
    }

    if let Some(path) = out {
        rsnes_core::png::write_png(std::path::Path::new(path), &buf, 256, 240)
            .unwrap_or_else(|e| { eprintln!("写 PNG 失败: {e}"); std::process::exit(1); });
        println!("已输出帧缓冲到 {path}");
    }
    if let Some(path) = wav_out {
        write_wav(path, &wav, 44100)
            .unwrap_or_else(|e| { eprintln!("写 WAV 失败: {e}"); std::process::exit(1); });
        println!("已输出音频到 {path}（{} 样本）", wav.len());
    }
}

/// 查找 FDS BIOS：ROM 同目录 → exe 目录 → 工作目录，文件名 Disksys.rom。
fn find_bios(rom_path: &str) -> Option<Vec<u8>> {
    let mut candidates: Vec<std::path::PathBuf> = Vec::new();
    let p = std::path::Path::new(rom_path);
    if let Some(dir) = p.parent() {
        candidates.push(dir.join("Disksys.rom"));
        candidates.push(dir.join("disksys.rom"));
    }
    if let Ok(exe) = std::env::current_exe() {
        if let Some(dir) = exe.parent() {
            candidates.push(dir.join("Disksys.rom"));
            candidates.push(dir.join("disksys.rom"));
        }
    }
    candidates.push(std::path::PathBuf::from("Disksys.rom"));
    candidates.push(std::path::PathBuf::from("disksys.rom"));
    for c in candidates {
        if let Ok(bytes) = std::fs::read(&c) {
            if bytes.len() == 8192 {
                return Some(bytes);
            }
        }
    }
    None
}

/// 写 16-bit PCM 单声道 WAV（手写头，无外部依赖）。
fn write_wav(path: &str, samples: &[f32], rate: u32) -> std::io::Result<()> {
    let mut pcm = Vec::with_capacity(samples.len() * 2);
    for &s in samples {
        let v = (s.clamp(-1.0, 1.0) * 32767.0) as i16;
        pcm.extend_from_slice(&v.to_le_bytes());
    }
    let mut out = Vec::with_capacity(44 + pcm.len());
    out.extend_from_slice(b"RIFF");
    out.extend_from_slice(&((36 + pcm.len()) as u32).to_le_bytes());
    out.extend_from_slice(b"WAVEfmt ");
    out.extend_from_slice(&16u32.to_le_bytes());
    out.extend_from_slice(&1u16.to_le_bytes()); // PCM
    out.extend_from_slice(&1u16.to_le_bytes()); // mono
    out.extend_from_slice(&rate.to_le_bytes());
    out.extend_from_slice(&(rate * 2).to_le_bytes()); // byte rate
    out.extend_from_slice(&2u16.to_le_bytes()); // block align
    out.extend_from_slice(&16u16.to_le_bytes()); // bits
    out.extend_from_slice(b"data");
    out.extend_from_slice(&(pcm.len() as u32).to_le_bytes());
    out.extend_from_slice(&pcm);
    std::fs::write(path, out)
}
