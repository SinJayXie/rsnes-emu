//! 存档状态序列化基础设施：手写二进制读写器（不引 serde），
//! 供 [`Nes`](crate::nes::Nes) 的 save_state / load_state 及各组件使用。
//!
//! 约定：
//! - 所有多字节整数为小端序。
//! - `bytes`/`vec` 先写 u32 长度再写内容（load 侧校验长度）。
//! - 读侧任何越界/长度不匹配返回 [`StateError`]，调用方据此中止且不破坏现场。

/// 存档状态加载错误。
#[derive(Debug)]
pub struct StateError(pub String);

impl std::fmt::Display for StateError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "存档状态错误: {}", self.0)
    }
}

impl std::error::Error for StateError {}

/// 存档状态文件头魔数（含版本号 1）。
pub const STATE_MAGIC: &[u8] = b"RSNES\x01";

type Res<T> = Result<T, StateError>;

/// 状态写出器。
pub struct StateWriter {
    buf: Vec<u8>,
}

impl StateWriter {
    pub fn new() -> Self {
        Self { buf: Vec::with_capacity(1 << 16) }
    }

    /// 完成写出（返回字节流）。
    pub fn finish(self) -> Vec<u8> {
        self.buf
    }

    pub fn write_u8(&mut self, v: u8) {
        self.buf.push(v);
    }

    pub fn write_bool(&mut self, v: bool) {
        self.buf.push(v as u8);
    }

    pub fn write_u16(&mut self, v: u16) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_u32(&mut self, v: u32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_u64(&mut self, v: u64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_f32(&mut self, v: f32) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    pub fn write_f64(&mut self, v: f64) {
        self.buf.extend_from_slice(&v.to_le_bytes());
    }

    /// 写固定大小数组（不写长度前缀）。
    pub fn write_array<const N: usize>(&mut self, a: &[u8; N]) {
        self.buf.extend_from_slice(a);
    }

    /// 写定长 slice（不写长度前缀，调用方保证长度约定一致）。
    pub fn write_slice(&mut self, a: &[u8]) {
        self.buf.extend_from_slice(a);
    }

    /// 写动态长度内容：u32 长度 + 内容。
    pub fn write_len_prefixed(&mut self, a: &[u8]) {
        self.write_u32(a.len() as u32);
        self.buf.extend_from_slice(a);
    }
}

/// 状态读入器。
pub struct StateReader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> StateReader<'a> {
    pub fn new(buf: &'a [u8]) -> Self {
        Self { buf, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Res<&'a [u8]> {
        if self.pos + n > self.buf.len() {
            return Err(StateError(format!(
                "数据不足：需要 {} 字节，剩余 {}（位置 {}）",
                n,
                self.buf.len() - self.pos,
                self.pos
            )));
        }
        let s = &self.buf[self.pos..self.pos + n];
        self.pos += n;
        Ok(s)
    }

    pub fn read_u8(&mut self) -> Res<u8> {
        Ok(self.take(1)?[0])
    }

    pub fn read_bool(&mut self) -> Res<bool> {
        Ok(self.read_u8()? != 0)
    }

    pub fn read_u16(&mut self) -> Res<u16> {
        let s = self.take(2)?;
        Ok(u16::from_le_bytes([s[0], s[1]]))
    }

    pub fn read_u32(&mut self) -> Res<u32> {
        let s = self.take(4)?;
        Ok(u32::from_le_bytes([s[0], s[1], s[2], s[3]]))
    }

    pub fn read_u64(&mut self) -> Res<u64> {
        let s = self.take(8)?;
        Ok(u64::from_le_bytes(s.try_into().unwrap()))
    }

    pub fn read_f32(&mut self) -> Res<f32> {
        let s = self.take(4)?;
        Ok(f32::from_le_bytes(s.try_into().unwrap()))
    }

    pub fn read_f64(&mut self) -> Res<f64> {
        let s = self.take(8)?;
        Ok(f64::from_le_bytes(s.try_into().unwrap()))
    }

    /// 读固定大小数组。
    pub fn read_array<const N: usize>(&mut self) -> Res<[u8; N]> {
        let s = self.take(N)?;
        let mut a = [0u8; N];
        a.copy_from_slice(s);
        Ok(a)
    }

    /// 读定长内容（不读长度前缀）。
    pub fn read_slice(&mut self, n: usize) -> Res<Vec<u8>> {
        Ok(self.take(n)?.to_vec())
    }

    /// 读动态长度内容（先读 u32 长度）。
    pub fn read_len_prefixed(&mut self) -> Res<Vec<u8>> {
        let n = self.read_u32()? as usize;
        self.take(n).map(|s| s.to_vec())
    }
}

/// CRC32（IEEE 802.3，多项式 0xEDB88320），逐字节查表免缓存。
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc: u32 = 0xFFFF_FFFF;
    for &b in data {
        crc ^= b as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    !crc
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let mut w = StateWriter::new();
        w.write_u16(0x1234);
        w.write_bool(true);
        w.write_u64(0xDEAD_BEEF_CAFE_0001);
        w.write_f64(0.25);
        w.write_array(&[9u8; 4]);
        w.write_len_prefixed(&[1, 2, 3]);
        let bytes = w.finish();

        let mut r = StateReader::new(&bytes);
        assert_eq!(r.read_u16().unwrap(), 0x1234);
        assert!(r.read_bool().unwrap());
        assert_eq!(r.read_u64().unwrap(), 0xDEAD_BEEF_CAFE_0001);
        assert_eq!(r.read_f64().unwrap(), 0.25);
        assert_eq!(r.read_array::<4>().unwrap(), [9; 4]);
        assert_eq!(r.read_len_prefixed().unwrap(), vec![1, 2, 3]);
        assert!(r.read_u8().is_err()); // 越界报错
    }

    #[test]
    fn crc32_known_value() {
        // IEEE CRC32 标准测试向量："123456789" → 0xCBF43926。
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }
}
