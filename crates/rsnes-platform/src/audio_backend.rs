//! cpal 音频输出后端：SPSC 环形缓冲 + 输出流。
//!
//! 模拟线程（生产者）经 [`AudioSink::push`] 写入 f32 样本；
//! cpal 回调（消费者）在实时音频线程弹出并送声卡。
//! 无锁：仅两个 `AtomicUsize` 游标，缓冲容量 2 的幂。

use std::cell::UnsafeCell;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

/// SPSC 环形缓冲（容量 2 的幂）。模拟线程写、音频回调读。
///
/// 安全性：读/写游标由生产者/消费者各自独占推进，双方永不同时访问
/// 同一下标（`write - read` 保证已提交槽位只有消费者读、空槽位只有
/// 生产者写），故 `UnsafeCell` 足够，无需锁。
pub struct AudioRing {
    buf: UnsafeCell<Box<[f32]>>,
    mask: usize,
    read: AtomicUsize,
    write: AtomicUsize,
    /// 丢弃计数（缓冲满时生产端丢最旧，用于诊断）。
    dropped: AtomicUsize,
}

unsafe impl Sync for AudioRing {}

const RING_SAMPLES: usize = 1 << 14; // 16384 ≈ 371ms @44.1kHz

impl AudioRing {
    fn new() -> Arc<Self> {
        Arc::new(Self {
            buf: UnsafeCell::new(vec![0.0; RING_SAMPLES].into_boxed_slice()),
            mask: RING_SAMPLES - 1,
            read: AtomicUsize::new(0),
            write: AtomicUsize::new(0),
            dropped: AtomicUsize::new(0),
        })
    }

    fn len(&self) -> usize {
        self.write.load(Ordering::Acquire).wrapping_sub(self.read.load(Ordering::Acquire)) & self.mask
    }

    /// 水位（0.0..1.0）。
    pub fn fill_ratio(&self) -> f32 {
        self.len() as f32 / self.mask as f32
    }

    fn push(&self, s: f32) {
        loop {
            let w = self.write.load(Ordering::Relaxed);
            let r = self.read.load(Ordering::Acquire);
            if w.wrapping_sub(r) & self.mask == self.mask {
                // 满：推进读指针丢最旧一个样本，保持实时性。
                self.read.store(r.wrapping_add(1), Ordering::Release);
                self.dropped.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            // SAFETY：SPSC 协议保证该槽位当前只有生产者写（见类型注释）。
            unsafe {
                (*self.buf.get())[w & self.mask] = s;
            }
            self.write.store(w.wrapping_add(1), Ordering::Release);
            return;
        }
    }

    fn pop(&self) -> Option<f32> {
        let r = self.read.load(Ordering::Relaxed);
        let w = self.write.load(Ordering::Acquire);
        if r == w {
            return None;
        }
        // SAFETY：SPSC 协议保证该槽位当前只有消费者读（见类型注释）。
        let v = unsafe { (*self.buf.get())[r & self.mask] };
        self.read.store(r.wrapping_add(1), Ordering::Release);
        Some(v)
    }

    fn total_dropped(&self) -> usize {
        self.dropped.load(Ordering::Relaxed)
    }
}

/// 音频输出句柄。Drop 时停止流。
pub struct AudioBackend {
    ring: Arc<AudioRing>,
    stream: Option<cpal::Stream>,
    /// 设备实际输出采样率（供核心 set_output_rate）。
    pub output_rate: f64,
}

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};

impl AudioBackend {
    /// 打开默认输出设备。失败返回错误信息。
    pub fn open() -> Result<Self, String> {
        let device = cpal::default_host()
            .default_output_device()
            .ok_or("无默认音频输出设备")?;
        let supported = device
            .default_output_config()
            .map_err(|e| format!("查询默认音频配置失败: {e}"))?;
        let rate = supported.sample_rate().0 as f64;
        let config: cpal::StreamConfig = supported.into();
        let ring = AudioRing::new();
        let ring_cb = Arc::clone(&ring);
        let err_fn = |e| eprintln!("音频流错误: {e}");
        let stream = device
            .build_output_stream(
                &config,
                move |out: &mut [f32], _: &cpal::OutputCallbackInfo| {
                    for slot in out.iter_mut() {
                        *slot = ring_cb.pop().unwrap_or(0.0);
                    }
                },
                err_fn,
                None,
            )
            .map_err(|e| format!("构建音频输出流失败: {e}"))?;
        stream.play().map_err(|e| format!("启动音频流失败: {e}"))?;
        Ok(Self { ring, stream: Some(stream), output_rate: rate })
    }

    /// 生产端句柄：模拟线程推样本。
    pub fn sink(&self) -> AudioSink {
        AudioSink { ring: Arc::clone(&self.ring) }
    }

    /// 缓冲水位（0.0..1.0）。
    pub fn fill_ratio(&self) -> f32 {
        self.ring.fill_ratio()
    }

    /// 累计丢弃样本数。
    pub fn total_dropped(&self) -> usize {
        self.ring.total_dropped()
    }
}

/// 模拟线程侧的生产句柄（可克隆语义：直接持有即可）。
pub struct AudioSink {
    ring: Arc<AudioRing>,
}

impl AudioSink {
    /// 推入一批 f32 样本。
    pub fn push(&self, samples: &[f32]) {
        for &s in samples {
            self.ring.push(s);
        }
    }

    /// 当前水位。
    pub fn fill_ratio(&self) -> f32 {
        self.ring.fill_ratio()
    }
}

impl Drop for AudioBackend {
    fn drop(&mut self) {
        self.stream = None; // 停止并释放输出流
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ring_push_pop_fifo() {
        let ring = AudioRing::new();
        for i in 0..100 {
            ring.push(i as f32);
        }
        for i in 0..100 {
            assert_eq!(ring.pop(), Some(i as f32));
        }
        assert_eq!(ring.pop(), None);
    }

    #[test]
    fn ring_overflow_drops_oldest() {
        let ring = AudioRing::new();
        // 有效容量 = RING_SAMPLES - 1。
        for i in 0..(RING_SAMPLES + 10) {
            ring.push(i as f32);
        }
        // 丢弃了 11 个最旧的，当前队头为 11。
        assert_eq!(ring.pop(), Some(11.0));
        assert_eq!(ring.total_dropped(), 11);
    }
}
