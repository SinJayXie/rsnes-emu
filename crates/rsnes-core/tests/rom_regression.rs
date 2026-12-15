//! 测试 ROM 回归（ROM 文件不入库）。
//!
//! 运行方式：设 `RSNES_ROM_DIR` 指向测试 ROM 目录（递归搜索 .nes/.bin），
//! 缺目录 / 缺 ROM 时 eprintln 后返回（skip，不计为失败）：
//! ```text
//! $env:RSNES_ROM_DIR = "path\to\roms"
//! cargo test -p rsnes-core --test rom_regression
//! ```
//!
//! 覆盖项：
//! - nestest：CPU 自动化模式跑 20000 条指令无 panic / 不 JAM。
//! - 6502_functional_test（Klaus Dormann 平坦 64K RAM 二进制）：入口 $0400，
//!   成功时 PC 停在 $3469。
//! - blargg PPU 套件（ppu_vbl_nmi / sprite_hit / sprite_overflow / scroll）：
//!   每个 ROM 冒烟跑 60 帧无 panic（加载失败如 mapper 未支持则跳过并说明）。

use std::path::{Path, PathBuf};

use rsnes_core::bus::{CpuBus, CpuMem};
use rsnes_core::cartridge::parse_ines;
use rsnes_core::cpu::Cpu;
use rsnes_core::mapper::Cartridge;
use rsnes_core::nes::Nes;

/// ROM 目录；未设置或不是有效目录时返回 None（各测试据此跳过）。
fn rom_dir() -> Option<PathBuf> {
    let dir = std::env::var_os("RSNES_ROM_DIR")?;
    let p = PathBuf::from(dir);
    if p.is_dir() {
        Some(p)
    } else {
        eprintln!("跳过：RSNES_ROM_DIR 不是有效目录 {p:?}");
        None
    }
}

/// 递归收集 dir 下相对路径（含目录名，小写化）包含 keyword 的 .nes/.bin 文件。
fn find_roms(dir: &Path, keyword: &str) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&d) else { continue };
        for e in entries.flatten() {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
                continue;
            }
            let is_rom = p
                .extension()
                .and_then(|s| s.to_str())
                .map_or(false, |s| s.eq_ignore_ascii_case("nes") || s.eq_ignore_ascii_case("bin"));
            let path_str = p.to_string_lossy().to_ascii_lowercase();
            if is_rom && path_str.contains(keyword) {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

#[test]
fn nestest_runs_20000_instructions() {
    let Some(dir) = rom_dir() else { return };
    let Some(path) = find_roms(&dir, "nestest.nes").into_iter().next() else {
        eprintln!("跳过 nestest：ROM 目录中无 nestest.nes");
        return;
    };
    let rom = std::fs::read(&path).unwrap_or_else(|e| panic!("读取 {:?} 失败: {e}", path));
    let img = parse_ines(&rom).expect("nestest.nes 头解析失败");
    let cart = std::rc::Rc::new(std::cell::RefCell::new(
        Cartridge::from_rom(img).expect("nestest 需要 mapper 0 卡带"),
    ));
    let mut cpu = Cpu::new(CpuBus::new(cart));
    cpu.pc = 0xC000; // 自动化模式入口（跳过热启动段）
    for _ in 0..20_000 {
        let cycles = cpu.step();
        assert!(cycles > 0, "step 周期数必须为正");
        assert!(!cpu.halted(), "nestest 在 20000 条内 JAM 于 PC={:04X}", cpu.pc);
    }
    eprintln!("nestest 20000 条指令执行完毕，累计 {} 周期", cpu.cycle_total);
}

/// 平坦 64K RAM 总线：6502_functional_test 要求全地址空间 RAM
/// （测试会自行在高地址写 BRK/IRQ 向量）。
struct FlatRam([u8; 0x10000]);

impl CpuMem for FlatRam {
    fn read(&mut self, addr: u16) -> u8 {
        self.0[addr as usize]
    }
    fn write(&mut self, addr: u16, val: u8) {
        self.0[addr as usize] = val;
    }
    fn take_pending_dma(&mut self) -> Option<u8> {
        None
    }
    fn write_oam_dma_byte(&mut self, _val: u8) {}
}

#[test]
fn functional_test_reaches_success_trap() {
    let Some(dir) = rom_dir() else { return };
    // 优先 6502_functional_test*.bin（Klaus Dormann 平坦 64K RAM 二进制）。
    let candidates = find_roms(&dir, "functional");
    let pick = |p: &PathBuf| {
        let lower = p.to_string_lossy().to_ascii_lowercase();
        lower.contains("6502_functional_test")
    };
    let path = candidates
        .iter()
        .find(|p| pick(p))
        .or_else(|| candidates.iter().find(|p| {
            p.extension().and_then(|s| s.to_str()).map_or(false, |e| e.eq_ignore_ascii_case("bin"))
        }));
    let Some(path) = path else {
        eprintln!("跳过 functional test：ROM 目录中无 6502_functional_test 二进制");
        return;
    };
    let path = path.clone();
    let bin = std::fs::read(&path).unwrap_or_else(|e| panic!("读取 {:?} 失败: {e}", path));
    assert!(bin.len() <= 0x10000, "functional test 二进制应装载于 $0000 起");

    let mut bus = FlatRam([0; 0x10000]);
    bus.0[..bin.len()].copy_from_slice(&bin);
    let mut cpu = Cpu::new(bus);
    cpu.pc = 0x0400; // 文档规定入口

    const SUCCESS: u16 = 0x3469;
    const LIMIT: u64 = 100_000_000; // 指令上限（正常全程约数千万条）
    let mut steps: u64 = 0;
    while cpu.pc != SUCCESS {
        cpu.step();
        steps += 1;
        assert!(!cpu.halted(), "functional test JAM 于 PC={:04X}", cpu.pc);
        assert!(
            steps < LIMIT,
            "functional test 未在 {LIMIT} 条指令内到达成功地址（PC={:04X}）",
            cpu.pc
        );
    }
    eprintln!(
        "6502_functional_test 通过：PC 停在 {SUCCESS:04X}，共 {steps} 条指令 / {} 周期",
        cpu.cycle_total
    );
}

/// blargg PPU 套件冒烟：每个匹配 ROM 跑 60 帧，无 panic 即通过。
fn ppu_rom_smoke(keyword: &str) {
    let Some(dir) = rom_dir() else { return };
    let files = find_roms(&dir, keyword);
    if files.is_empty() {
        eprintln!("跳过 {keyword}：ROM 目录中无匹配文件");
        return;
    }
    for path in files {
        let Ok(rom) = std::fs::read(&path) else {
            eprintln!("跳过 {:?}：读取失败", path);
            continue;
        };
        let mut nes = match Nes::load_rom(&rom) {
            Ok(n) => n,
            Err(e) => {
                // 如 ppu_vbl_nmi 为 MMC1，本期核心仅支持 mapper 0/2/3，跳过并说明。
                eprintln!("跳过 {:?}：核心不支持该 ROM（{e:?}）", path);
                continue;
            }
        };
        for _ in 0..60 {
            nes.run_frame();
        }
        eprintln!("{:?}：60 帧执行无异常", path);
    }
}

#[test]
fn ppu_vbl_nmi_smoke() {
    ppu_rom_smoke("vbl");
}

#[test]
fn sprite_hit_smoke() {
    ppu_rom_smoke("sprite_hit");
}

#[test]
fn sprite_overflow_smoke() {
    ppu_rom_smoke("sprite_overflow");
}

#[test]
fn scroll_smoke() {
    ppu_rom_smoke("scroll");
}
