//! 手写 RGBA8 PNG 编码（zlib stored block，无压缩），核心 crate 零外部依赖。
//! 供 headless example 与 UI 截图共用。

/// 写 RGBA8 PNG：每像素 4 字节（R,G,B,A），尺寸 w×h。
pub fn write_png(path: &std::path::Path, px: &[u8], w: u32, h: u32) -> std::io::Result<()> {
    // 原始数据：每行前置 1 字节 filter（0 = None）。
    let mut raw = Vec::with_capacity(h as usize * (1 + w as usize * 4));
    for row in 0..h as usize {
        raw.push(0);
        raw.extend_from_slice(&px[row * w as usize * 4..(row + 1) * w as usize * 4]);
    }

    // zlib 流：头 + stored deflate 块（每块 ≤65535 字节）+ adler32。
    let mut zlib = vec![0x78, 0x01];
    let mut chunks = raw.chunks(65535).peekable();
    while let Some(blk) = chunks.next() {
        zlib.push(if chunks.peek().is_none() { 1 } else { 0 }); // BFINAL + BTYPE=00
        let len = blk.len() as u16;
        zlib.extend_from_slice(&len.to_le_bytes());
        zlib.extend_from_slice(&(!len).to_le_bytes());
        zlib.extend_from_slice(blk);
    }
    zlib.extend_from_slice(&adler32(&raw).to_be_bytes());

    let mut png = vec![0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A];
    let mut ihdr = Vec::with_capacity(13);
    ihdr.extend_from_slice(&w.to_be_bytes());
    ihdr.extend_from_slice(&h.to_be_bytes());
    ihdr.extend_from_slice(&[8, 6, 0, 0, 0]); // 8bit RGBA，无压缩/滤波/隔行
    push_chunk(&mut png, b"IHDR", &ihdr);
    push_chunk(&mut png, b"IDAT", &zlib);
    push_chunk(&mut png, b"IEND", &[]);
    std::fs::write(path, png)
}

/// 追加一个 PNG chunk：len + type + data + crc32(type+data)。
fn push_chunk(out: &mut Vec<u8>, tag: &[u8; 4], data: &[u8]) {
    out.extend_from_slice(&(data.len() as u32).to_be_bytes());
    out.extend_from_slice(tag);
    out.extend_from_slice(data);
    let mut crc_input = Vec::with_capacity(4 + data.len());
    crc_input.extend_from_slice(tag);
    crc_input.extend_from_slice(data);
    out.extend_from_slice(&crc32(&crc_input).to_be_bytes());
}

fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        crc ^= u32::from(b);
        for _ in 0..8 {
            crc = if crc & 1 != 0 { (crc >> 1) ^ 0xEDB8_8320 } else { crc >> 1 };
        }
    }
    !crc
}

fn adler32(data: &[u8]) -> u32 {
    let (mut a, mut b) = (1u32, 0u32);
    for &x in data {
        a = (a + u32::from(x)) % 65521;
        b = (b + a) % 65521;
    }
    (b << 16) | a
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn png_structure_valid() {
        let px = [255u8, 0, 0, 255, 0, 0, 255, 255];
        let dir = std::env::temp_dir().join("rsnes_png_test");
        std::fs::create_dir_all(&dir).unwrap();
        let path = dir.join("t.png");
        write_png(&path, &px, 2, 1).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        // PNG 签名 + IHDR（宽高）+ IDAT（zlib stored）+ IEND，均为合法 chunk。
        assert!(bytes.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]));
        // IHDR 宽高 = 2×1（大端）。
        let ihdr_pos = bytes.windows(4).position(|w| w == b"IHDR").unwrap();
        assert_eq!(&bytes[ihdr_pos + 4..ihdr_pos + 8], &2u32.to_be_bytes());
        assert_eq!(&bytes[ihdr_pos + 8..ihdr_pos + 12], &1u32.to_be_bytes());
        assert!(bytes.windows(4).any(|w| w == b"IDAT"));
        assert!(bytes.windows(4).any(|w| w == b"IEND"));
        let _ = std::fs::remove_file(&path);
    }
}
