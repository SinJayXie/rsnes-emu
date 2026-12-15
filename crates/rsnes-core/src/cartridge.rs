//! iNES / NES 2.0 ROM 头解析与镜像（.nes 文件）。
//!
//! 头部 16 字节布局：
//! 0-3   magic "NES\x1a"
//! 4     PRG ROM 大小（16KB 单位；NES 2.0 特殊编码见下）
//! 5     CHR ROM 大小（8KB 单位；0 表示 CHR RAM）
//! 6     flag6：D0 垂直镜像/D1 四屏/D2 trainer/D3 电池；D4-D7 = mapper 低半字节
//! 7     flag7：D2-D3=0x2 表示 NES 2.0；D4-D7 = mapper 高半字节
//! 8     flag8：NES 2.0 时 mapper 号的高 8 位
//! 9     flag9：NES 2.0 且低/高 nibble == 0xF 时，flag4/flag5 采用指数-乘数编码

/// 显存镜像方式。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Mirroring {
    /// 水平镜像：$2000/$2400 同屏，$2800/$2C00 同屏。
    Horizontal,
    /// 垂直镜像：$2000/$2800 同屏，$2400/$2C00 同屏。
    Vertical,
    /// 四屏独立：卡带自带 4KB 显存。
    FourScreen,
}

/// 解析错误：携带明确原因。
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ParseError(pub String);

impl std::fmt::Display for ParseError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "ROM 解析失败: {}", self.0)
    }
}

impl std::error::Error for ParseError {}

/// 解析后的 ROM 镜像数据。
#[derive(Debug, Clone)]
pub struct RomImage {
    /// PRG ROM（16KB 单位的整数倍）。
    pub prg_rom: Vec<u8>,
    /// CHR ROM（可为空 = CHR RAM）。
    pub chr_rom: Vec<u8>,
    /// CHR RAM 大小（CHR ROM 存在时为 0）。
    pub chr_ram_size: usize,
    /// 显存镜像方式（由头或 mapper 决定）。
    pub mirroring: Mirroring,
    /// 是否带电池存档。
    pub battery: bool,
    /// mapper 号（iNES 8 位 / NES 2.0 12 位）。
    pub mapper: u16,
    /// 是否为 NES 2.0 格式。
    pub is_nes2: bool,
}

/// 指数-乘数编码（NES 2.0 flags9 nibble == 0xF 时使用）：
/// size = 2^exponent * (multiplier * 2 + 1)，exponent = v >> 2，multiplier = v & 3。
fn decode_ext_size(v: u8) -> usize {
    (1usize << (v >> 2)) * ((v as usize & 3) * 2 + 1)
}

/// 构造解析错误的辅助函数。
fn err(msg: impl Into<String>) -> ParseError {
    ParseError(msg.into())
}

/// 解析 iNES / NES 2.0 头并提取 PRG/CHR 数据。
pub fn parse_ines(data: &[u8]) -> Result<RomImage, ParseError> {
    if data.len() < 16 {
        return Err(err("文件过短，不足 16 字节头部"));
    }
    if &data[0..4] != b"NES\x1a" {
        return Err(err("magic 不匹配，期望 \"NES\\x1a\""));
    }

    let flags6 = data[6];
    let flags7 = data[7];
    let flags9 = data[9];
    let is_nes2 = flags7 & 0x0C == 0x08;

    // PRG/CHR 大小：NES 2.0 且 flags9 对应 nibble == 0xF 时为指数-乘数编码。
    let prg_size = if is_nes2 && flags9 & 0x0F == 0x0F {
        decode_ext_size(data[4])
    } else {
        data[4] as usize * 16 * 1024
    };
    let chr_size = if is_nes2 && flags9 & 0xF0 == 0xF0 {
        decode_ext_size(data[5])
    } else {
        data[5] as usize * 8 * 1024
    };
    if prg_size == 0 {
        return Err(err("PRG ROM 大小为 0，不受支持"));
    }

    // 头之后可能存在 512 字节 trainer。
    let trainer = if flags6 & 0x04 != 0 { 512 } else { 0 };
    let prg_start = 16 + trainer;
    let chr_start = prg_start + prg_size;
    let total = chr_start + chr_size;
    if data.len() < total {
        return Err(err(format!(
            "文件不完整：期望至少 {total} 字节（头 16 + trainer {trainer} + PRG {prg_size} + CHR {chr_size}），实际 {}",
            data.len()
        )));
    }

    // mapper 号（iNES 标准）：低半字节 = flag6 >> 4，高半字节 = flag7 & 0xF0（本就位于 bit4-7）；
    // NES 2.0 再拼接 flag8 作为 bit8-15，共 12 位。
    let mapper12 = ((flags7 as u16) & 0xF0) | ((flags6 as u16) >> 4);
    let mapper = if is_nes2 {
        mapper12 | ((data[8] as u16) << 8)
    } else {
        mapper12
    };

    // 镜像：D1 置位为四屏（覆盖 D0），否则 D0=1 垂直 / D0=0 水平。
    let mirroring = if flags6 & 0x08 != 0 {
        Mirroring::FourScreen
    } else if flags6 & 0x01 != 0 {
        Mirroring::Vertical
    } else {
        Mirroring::Horizontal
    };

    Ok(RomImage {
        prg_rom: data[prg_start..chr_start].to_vec(),
        chr_rom: data[chr_start..total].to_vec(),
        chr_ram_size: if chr_size == 0 { 8 * 1024 } else { 0 },
        mirroring,
        battery: flags6 & 0x02 != 0,
        mapper,
        is_nes2,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 构造一个最小合法 ROM（16 字节头 + PRG + CHR，含 trainer 空间）。
    fn make_rom(flags4: u8, flags5: u8, flags6: u8, flags7: u8, flags8: u8, flags9: u8) -> Vec<u8> {
        let prg = flags4 as usize * 16 * 1024;
        let chr = flags5 as usize * 8 * 1024;
        make_rom_raw(flags4, flags5, flags6, flags7, flags8, flags9, prg, chr)
    }

    /// 构造指定数据长度的 ROM（NES 2.0 扩展编码时解码长度与 flag 字面值不同）。
    #[allow(clippy::too_many_arguments)]
    fn make_rom_raw(
        flags4: u8,
        flags5: u8,
        flags6: u8,
        flags7: u8,
        flags8: u8,
        flags9: u8,
        prg_len: usize,
        chr_len: usize,
    ) -> Vec<u8> {
        let trainer = if flags6 & 0x04 != 0 { 512 } else { 0 };
        let mut v = vec![0x4E, 0x45, 0x53, 0x1A, flags4, flags5, flags6, flags7, flags8, flags9];
        v.extend_from_slice(&[0u8; 6]);
        v.resize(16 + trainer + prg_len + chr_len, 0xAB);
        v
    }

    #[test]
    fn normal_nrom_header() {
        // 2x16K PRG + 1x8K CHR，水平镜像，mapper 0。
        let rom = make_rom(2, 1, 0x00, 0x00, 0, 0);
        let img = parse_ines(&rom).unwrap();
        assert_eq!(img.prg_rom.len(), 32 * 1024);
        assert_eq!(img.chr_rom.len(), 8 * 1024);
        assert_eq!(img.chr_ram_size, 0);
        assert_eq!(img.mirroring, Mirroring::Horizontal);
        assert!(!img.battery);
        assert_eq!(img.mapper, 0);
        assert!(!img.is_nes2);
        // PRG 数据来自头后偏移 16。
        assert!(img.prg_rom.iter().all(|&b| b == 0xAB));
    }

    #[test]
    fn nes2_extended_sizes() {
        // NES 2.0：flags7 D2-D3 = 0b10；flags9 低 nibble = 0xF 走指数-乘数编码。
        // flag4 = 0x52：2^(0x52>>2)=2^20 * (2*2+1)=5 → 5MiB PRG。
        let rom = make_rom_raw(0x52, 0x00, 0x00, 0x08, 0x00, 0x0F, 5 * 1024 * 1024, 0);
        let img = parse_ines(&rom).unwrap();
        assert!(img.is_nes2);
        assert_eq!(img.prg_rom.len(), 5 * 1024 * 1024);

        // CHR 同理：flags9 高 nibble = 0xF，flag5 = 0x32 → 2^12 * (2*2+1)=5 → 20KiB CHR。
        let rom = make_rom_raw(1, 0x32, 0x00, 0x08, 0x00, 0xF0, 16 * 1024, 20 * 1024);
        let img = parse_ines(&rom).unwrap();
        assert_eq!(img.chr_rom.len(), 20 * 1024);
    }

    #[test]
    fn nes2_mapper_12bit() {
        // mapper 号 12 位：flag8 高 8 位 + flag7 高 nibble + flag6 高 nibble。
        // 例：mapper 0x123 → flag6 = 0x30, flag7 = 0x28, flag8 = 0x01。
        let rom = make_rom(2, 1, 0x30, 0x28, 0x01, 0x00);
        let img = parse_ines(&rom).unwrap();
        assert_eq!(img.mapper, 0x123);
    }

    #[test]
    fn mirroring_flags() {
        // 垂直镜像：flag6 D0=1。
        let img = parse_ines(&make_rom(1, 1, 0x01, 0x00, 0, 0)).unwrap();
        assert_eq!(img.mirroring, Mirroring::Vertical);
        // 四屏：flag6 D1=1 覆盖 D0。
        let img = parse_ines(&make_rom(1, 1, 0x09, 0x00, 0, 0)).unwrap();
        assert_eq!(img.mirroring, Mirroring::FourScreen);
    }

    #[test]
    fn mapper_nibble_extraction() {
        // Mapper 1：flag6 高 nibble=1，flag7 高 nibble=0。
        let img = parse_ines(&make_rom(2, 1, 0x10, 0x00, 0, 0)).unwrap();
        assert_eq!(img.mapper, 1);
        // Mapper 2 (UxROM)：flag6 高 nibble=2。
        let img = parse_ines(&make_rom(4, 0, 0x20, 0x00, 0, 0)).unwrap();
        assert_eq!(img.mapper, 2);
        // Mapper 3 (CNROM) 带电池：flag6 高 nibble=3 + 电池位。
        let img = parse_ines(&make_rom(2, 2, 0x32, 0x00, 0, 0)).unwrap();
        assert_eq!(img.mapper, 3);
        assert!(img.battery);
        // Mapper 30：高 nibble 在 flag7（=0x10）。
        let img = parse_ines(&make_rom(2, 1, 0xE0, 0x10, 0, 0)).unwrap();
        assert_eq!(img.mapper, 0x1E);
    }

    #[test]
    fn chr_ram_when_chr_size_zero() {
        // UxROM 典型：无 CHR ROM → CHR RAM 8KB。
        let img = parse_ines(&make_rom(4, 0, 0x20, 0x00, 0, 0)).unwrap();
        assert!(img.chr_rom.is_empty());
        assert_eq!(img.chr_ram_size, 8 * 1024);
    }

    #[test]
    fn trainer_skipped() {
        // trainer 512 字节夹在头与 PRG 之间。
        let mut rom = make_rom(1, 1, 0x04, 0x00, 0, 0);
        for b in rom[16..16 + 512].iter_mut() {
            *b = 0xEE;
        }
        let img = parse_ines(&rom).unwrap();
        assert_eq!(img.prg_rom.len(), 16 * 1024);
        // PRG 应从偏移 16+512 开始，不含 trainer 数据。
        assert!(img.prg_rom.iter().all(|&b| b == 0xAB));
    }

    #[test]
    fn parse_errors() {
        // magic 错误。
        let mut rom = make_rom(1, 1, 0, 0, 0, 0);
        rom[0] = b'X';
        assert!(parse_ines(&rom).is_err());
        // 长度不足。
        assert!(parse_ines(&[0u8; 8]).is_err());
        // 文件不完整：声明 2x16K PRG 但只提供 1x16K。
        let mut rom = make_rom(2, 1, 0, 0, 0, 0);
        rom.truncate(16 + 16 * 1024);
        let err = parse_ines(&rom).unwrap_err();
        assert!(err.0.contains("文件不完整"));
        // PRG 为 0。
        let rom = make_rom(0, 1, 0, 0, 0, 0);
        let err = parse_ines(&rom).unwrap_err();
        assert!(err.0.contains("PRG ROM 大小为 0"));
    }
}
