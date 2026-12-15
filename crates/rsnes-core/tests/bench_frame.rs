//! 单帧耗时基准：跑 300 帧计时，打印平均单帧耗时并断言宽松上界。
//!
//! release 语义验证（CI / 本地）：
//! ```text
//! cargo test -p rsnes-core --release --test bench_frame
//! ```
//! `cargo test`（debug）下仅做量级检查（阈值放宽，防 debug 构建误报）。

use rsnes_core::nes::Nes;

/// 合成 NROM 测试 ROM（与 nes.rs 单元测试相同）：调色板 + 命名表填充后
/// 开背景渲染与 NMI，进入自旋 —— 代表典型渲染负载。
fn bench_rom() -> Vec<u8> {
    let code: [u8; 69] = [
        0x78, 0xD8, 0xA9, 0x00, 0x8D, 0x00, 0x20, 0x8D, 0x01, 0x20, 0xA9, 0x3F, 0x8D, 0x06, 0x20,
        0xA9, 0x00, 0x8D, 0x06, 0x20, 0xA2, 0x00, 0x8A, 0x8D, 0x07, 0x20, 0xE8, 0xE0, 0x20, 0xD0,
        0xF7, 0xA9, 0x20, 0x8D, 0x06, 0x20, 0xA9, 0x00, 0x8D, 0x06, 0x20, 0xA2, 0x04, 0xA0, 0x00,
        0xA9, 0x01, 0x8D, 0x07, 0x20, 0x88, 0xD0, 0xF8, 0xCA, 0xD0, 0xF3, 0xA9, 0x0A, 0x8D, 0x01,
        0x20, 0xA9, 0x80, 0x8D, 0x00, 0x20, 0x4C, 0x42, 0x80,
    ];
    let mut prg = vec![0u8; 32768];
    prg[..code.len()].copy_from_slice(&code);
    prg[0x7FD0] = 0x40; // RTI
    prg[0x7FFA] = 0xD0;
    prg[0x7FFB] = 0xFF; // NMI → $FFD0
    prg[0x7FFC] = 0x00;
    prg[0x7FFD] = 0x80; // Reset → $8000
    prg[0x7FFE] = 0xD0;
    prg[0x7FFF] = 0xFF; // IRQ/BRK → $FFD0
    let mut rom = vec![0x4E, 0x45, 0x53, 0x1A, 2, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
    rom.extend_from_slice(&prg);
    rom.extend_from_slice(&[0x55u8; 8192]);
    rom
}

#[test]
fn frame_time_300_frames() {
    let mut nes = Nes::load_rom(&bench_rom()).unwrap();
    // 预热：让程序完成初始化并进入渲染稳态。
    for _ in 0..5 {
        nes.run_frame();
    }

    const N: u32 = 300;
    let start = std::time::Instant::now();
    for _ in 0..N {
        std::hint::black_box(nes.run_frame());
    }
    let total = start.elapsed();
    let avg = total / N;
    println!(
        "单帧耗时：平均 {avg:?}（{N} 帧共 {total:?}，即 {:.3} ms/帧）",
        total.as_secs_f64() * 1000.0 / f64::from(N)
    );

    if cfg!(debug_assertions) {
        // debug 构建：只做量级检查（无优化，慢一个数量级属正常）。
        assert!(avg.as_millis() < 100, "debug 单帧均值 {avg:?} 异常偏慢");
    } else {
        // release 语义：宽松上界 3ms（真实值见上方打印，目标远低于 0.3ms）。
        assert!(avg.as_secs_f64() < 0.003, "release 单帧均值 {avg:?} 超过 3ms");
    }
}
