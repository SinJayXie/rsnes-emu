//! nestest 对拍集成测试。
//!
//! 运行方式（缺 ROM 时自动跳过，不计为失败）：
//! ```text
//! set NESTEST_ROM=path\to\nestest.nes
//! set NESTEST_LOG=path\to\nestest.log
//! cargo test -p rsnes-core --test nestest_test
//! ```
//!
//! 自动化模式：reset 后手动设 PC=$C000，逐条 step 与
//! nestest.log 的 (PC, A, X, Y, P, SP, CYCLE) 对拍；P 忽略 bit5。

use rsnes_core::bus::CpuBus;
use rsnes_core::cartridge::parse_ines;
use rsnes_core::cpu::Cpu;
use rsnes_core::mapper::Cartridge;

/// 一行日志的期望状态。
struct Expect {
    pc: u16,
    a: u8,
    x: u8,
    y: u8,
    p: u8,
    sp: u8,
    cyc: u64,
}

fn hex8(tok: &str) -> Option<u8> {
    u8::from_str_radix(tok, 16).ok()
}

/// 解析 nestest.log 一行：首个 4 位十六进制 token 为 PC，
/// 之后按前缀提取 A:/X:/Y:/P:/SP:/CYC:。
fn parse_line(line: &str) -> Option<Expect> {
    let mut pc = None;
    let (mut a, mut x, mut y, mut p, mut sp) = (None, None, None, None, None);
    let mut cyc = None;
    for tok in line.split_whitespace() {
        if pc.is_none() && tok.len() == 4 && tok.bytes().all(|b| b.is_ascii_hexdigit()) {
            pc = u16::from_str_radix(tok, 16).ok();
            continue;
        }
        if let Some(v) = tok.strip_prefix("A:") {
            a = hex8(v);
        } else if let Some(v) = tok.strip_prefix("X:") {
            x = hex8(v);
        } else if let Some(v) = tok.strip_prefix("Y:") {
            y = hex8(v);
        } else if let Some(v) = tok.strip_prefix("P:") {
            p = hex8(v);
        } else if let Some(v) = tok.strip_prefix("SP:") {
            sp = hex8(v);
        } else if let Some(v) = tok.strip_prefix("CYC:") {
            cyc = v.parse::<u64>().ok();
        }
    }
    Some(Expect {
        pc: pc?,
        a: a?,
        x: x?,
        y: y?,
        p: p?,
        sp: sp?,
        cyc: cyc?,
    })
}

#[test]
fn nestest_trace_matches() {
    let Some(rom_path) = std::env::var_os("NESTEST_ROM") else {
        eprintln!("跳过 nestest：未设置 NESTEST_ROM 环境变量");
        return;
    };
    let Some(log_path) = std::env::var_os("NESTEST_LOG") else {
        eprintln!("跳过 nestest：未设置 NESTEST_LOG 环境变量");
        return;
    };
    let Ok(rom) = std::fs::read(&rom_path) else {
        eprintln!("跳过 nestest：无法读取 ROM 文件 {rom_path:?}");
        return;
    };
    let Ok(log) = std::fs::read_to_string(&log_path) else {
        eprintln!("跳过 nestest：无法读取日志文件 {log_path:?}");
        return;
    };

    let img = parse_ines(&rom).expect("nestest.nes 头解析失败");
    let cart = std::rc::Rc::new(std::cell::RefCell::new(
        Cartridge::from_rom(img).expect("nestest 需要 mapper 0 卡带"),
    ));
    let mut cpu = Cpu::new(CpuBus::new(cart));
    assert_eq!(cpu.cycle_total, 7, "reset 应消耗 7 周期");
    // 自动化模式：跳过热启动段，直接从 $C000 开始。
    cpu.pc = 0xC000;

    let mut line_no = 0usize;
    for line in log.lines() {
        let Some(exp) = parse_line(line) else { continue };
        line_no += 1;

        // 指令执行前对拍（P 忽略 bit5：日志中恒为 1）。
        let mismatch = if cpu.pc != exp.pc {
            Some(format!("PC 期望 {:04X} 实际 {:04X}", exp.pc, cpu.pc))
        } else if cpu.a != exp.a {
            Some(format!("A 期望 {:02X} 实际 {:02X}", exp.a, cpu.a))
        } else if cpu.x != exp.x {
            Some(format!("X 期望 {:02X} 实际 {:02X}", exp.x, cpu.x))
        } else if cpu.y != exp.y {
            Some(format!("Y 期望 {:02X} 实际 {:02X}", exp.y, cpu.y))
        } else if (cpu.p ^ exp.p) & 0xDF != 0 {
            Some(format!("P 期望 {:02X} 实际 {:02X}（忽略 bit5）", exp.p, cpu.p))
        } else if cpu.sp != exp.sp {
            Some(format!("SP 期望 {:02X} 实际 {:02X}", exp.sp, cpu.sp))
        } else if cpu.cycle_total != exp.cyc {
            Some(format!("CYCLE 期望 {} 实际 {}", exp.cyc, cpu.cycle_total))
        } else {
            None
        };
        if let Some(msg) = mismatch {
            panic!("nestest 第 {line_no} 行首次不一致: {msg}\n日志行: {line}");
        }
        cpu.step();
    }

    eprintln!("nestest 对拍通过，共比对 {line_no} 行");
    assert!(line_no > 0, "nestest.log 未解析到任何有效行");
}
