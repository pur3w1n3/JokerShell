//! 解码统计：计数、后端信息与解码耗时直方图（p50/p95）。

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;
use std::time::Duration;

use serde::Serialize;

use crate::types::{DecoderCaps, DecoderId, DegradeReason};

/// 直方图桶宽（微秒）：100µs 一桶，1024 桶覆盖到约 102.4ms，超出计入最后一桶。
const BUCKET_US: u64 = 100;
const BUCKET_COUNT: usize = 1024;

/// 固定桶宽的无锁直方图（原子计数），用近似百分位替代保存全部样本。
#[derive(Debug)]
pub struct Histogram {
    buckets: Vec<AtomicU64>,
    count: AtomicU64,
    sum_us: AtomicU64,
    max_us: AtomicU64,
}

impl Default for Histogram {
    fn default() -> Self {
        Self::new()
    }
}

impl Histogram {
    pub fn new() -> Self {
        Self {
            buckets: (0..BUCKET_COUNT).map(|_| AtomicU64::new(0)).collect(),
            count: AtomicU64::new(0),
            sum_us: AtomicU64::new(0),
            max_us: AtomicU64::new(0),
        }
    }

    /// 记录一个耗时样本。
    pub fn record(&self, elapsed: Duration) {
        let us = u64::try_from(elapsed.as_micros()).unwrap_or(u64::MAX);
        let idx = usize::try_from(us / BUCKET_US)
            .unwrap_or(BUCKET_COUNT - 1)
            .min(BUCKET_COUNT - 1);
        self.buckets[idx].fetch_add(1, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_us.fetch_add(us, Ordering::Relaxed);
        self.max_us.fetch_max(us, Ordering::Relaxed);
    }

    pub fn count(&self) -> u64 {
        self.count.load(Ordering::Relaxed)
    }

    /// 平均值（毫秒）。
    pub fn mean_ms(&self) -> f64 {
        let n = self.count();
        if n == 0 {
            0.0
        } else {
            self.sum_us.load(Ordering::Relaxed) as f64 / n as f64 / 1000.0
        }
    }

    pub fn max_ms(&self) -> f64 {
        self.max_us.load(Ordering::Relaxed) as f64 / 1000.0
    }

    /// 近似百分位（毫秒）。`p` 取 (0,1]，例如 0.5 / 0.95 / 0.99。
    pub fn percentile_ms(&self, p: f64) -> f64 {
        let n = self.count();
        if n == 0 || !(0.0..=1.0).contains(&p) {
            return 0.0;
        }
        let target = ((n as f64) * p).ceil().max(1.0) as u64;
        let mut seen = 0u64;
        for (idx, bucket) in self.buckets.iter().enumerate() {
            seen += bucket.load(Ordering::Relaxed);
            if seen >= target {
                // 用桶中点近似（桶宽 100µs）。
                let us = idx as u64 * BUCKET_US + BUCKET_US / 2;
                return us as f64 / 1000.0;
            }
        }
        self.max_ms()
    }

    pub fn reset(&self) {
        for bucket in &self.buckets {
            bucket.store(0, Ordering::Relaxed);
        }
        self.count.store(0, Ordering::Relaxed);
        self.sum_us.store(0, Ordering::Relaxed);
        self.max_us.store(0, Ordering::Relaxed);
    }
}

/// 可变的后端/降级信息（低频写，读时加锁）。
#[derive(Debug, Default)]
struct BackendState {
    decoder: DecoderId,
    backend: String,
    caps: DecoderCaps,
    degrade: Option<DegradeReason>,
}

/// 管线统计：计数器 + 解码直方图 + 当前后端信息。
#[derive(Debug, Default)]
pub struct GfxStats {
    frames_in: AtomicU64,
    frames_out: AtomicU64,
    frames_dropped: AtomicU64,
    fallback_count: AtomicU64,
    errors: AtomicU64,
    decode: Histogram,
    backend: Mutex<BackendState>,
}

impl GfxStats {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn record_input(&self) {
        self.frames_in.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_output(&self) {
        self.frames_out.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_dropped(&self) {
        self.frames_dropped.fetch_add(1, Ordering::Relaxed);
    }

    pub fn record_decode(&self, elapsed: Duration, _decoder: DecoderId) {
        self.decode.record(elapsed);
    }

    pub fn record_error(&self, reason: DegradeReason) {
        self.errors.fetch_add(1, Ordering::Relaxed);
        if !matches!(reason, DegradeReason::InvalidData) {
            self.set_degrade(reason);
        }
    }

    pub fn record_fallback(&self, reason: DegradeReason) {
        self.fallback_count.fetch_add(1, Ordering::Relaxed);
        self.set_degrade(reason);
    }

    pub fn set_degrade(&self, reason: DegradeReason) {
        self.lock_backend().degrade = Some(reason);
    }

    pub fn configure(&self, decoder: DecoderId, backend: &str, caps: DecoderCaps) {
        let mut guard = self.lock_backend();
        guard.decoder = decoder;
        guard.backend = backend.to_string();
        guard.caps = caps;
    }

    fn lock_backend(&self) -> std::sync::MutexGuard<'_, BackendState> {
        self.backend
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn fallback_count(&self) -> u64 {
        self.fallback_count.load(Ordering::Relaxed)
    }

    /// 当前快照（日志 / UI 诊断）。
    pub fn snapshot(&self) -> GfxStatsSnapshot {
        let backend = self.lock_backend();
        GfxStatsSnapshot {
            decoder: backend.decoder.as_str().to_string(),
            decoder_path: backend.decoder.path_name().to_string(),
            backend: backend.backend.clone(),
            hardware: backend.caps.hardware,
            avc420: backend.caps.avc420,
            avc444: backend.caps.avc444,
            degrade_reason: backend.degrade.map(|r| r.as_str().to_string()),
            degrade_label: backend.degrade.map(|r| r.label().to_string()),
            frames_in: self.frames_in.load(Ordering::Relaxed),
            frames_out: self.frames_out.load(Ordering::Relaxed),
            frames_dropped: self.frames_dropped.load(Ordering::Relaxed),
            fallback_count: self.fallback_count.load(Ordering::Relaxed),
            errors: self.errors.load(Ordering::Relaxed),
            decode_p50_ms: self.decode.percentile_ms(0.50),
            decode_p95_ms: self.decode.percentile_ms(0.95),
            decode_max_ms: self.decode.max_ms(),
        }
    }
}

/// 可序列化的统计快照（日志 JSON / 前端诊断）。
#[derive(Clone, Debug, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct GfxStatsSnapshot {
    pub decoder: String,
    /// 粗分类：gpu / cpu / none。
    pub decoder_path: String,
    pub backend: String,
    pub hardware: bool,
    pub avc420: bool,
    pub avc444: bool,
    pub degrade_reason: Option<String>,
    pub degrade_label: Option<String>,
    pub frames_in: u64,
    pub frames_out: u64,
    pub frames_dropped: u64,
    pub fallback_count: u64,
    pub errors: u64,
    pub decode_p50_ms: f64,
    pub decode_p95_ms: f64,
    pub decode_max_ms: f64,
}

impl GfxStatsSnapshot {
    /// 单行摘要（日志用）。
    pub fn summary(&self) -> String {
        format!(
            "decoder={} path={} backend={} fallback={} frames={}/{} drop={} err={} decode p50={:.2}ms p95={:.2}ms max={:.2}ms{}",
            self.decoder,
            self.decoder_path,
            if self.backend.is_empty() { "-" } else { &self.backend },
            self.fallback_count,
            self.frames_out,
            self.frames_in,
            self.frames_dropped,
            self.errors,
            self.decode_p50_ms,
            self.decode_p95_ms,
            self.decode_max_ms,
            self.degrade_reason
                .as_deref()
                .map(|r| format!(" degrade={r}"))
                .unwrap_or_default(),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn histogram_percentiles() {
        let h = Histogram::new();
        for ms in [1u64, 2, 3, 4, 100] {
            h.record(Duration::from_millis(ms));
        }
        assert_eq!(h.count(), 5);
        assert!((h.mean_ms() - 22.0).abs() < 0.01);
        // p50 落在 3ms 桶（100µs 桶宽，容差 0.1ms）。
        assert!(
            (h.percentile_ms(0.50) - 3.0).abs() < 0.2,
            "{}",
            h.percentile_ms(0.5)
        );
        // p95 是第 5 个样本（100ms），落在最后一桶附近。
        assert!(h.percentile_ms(0.95) >= 99.9);
        assert!((h.percentile_ms(0.0) - 1.0).abs() < 0.2);
        h.reset();
        assert_eq!(h.count(), 0);
        assert_eq!(h.percentile_ms(0.5), 0.0);
    }

    #[test]
    fn stats_snapshot_reports_backend_and_degrade() {
        let stats = GfxStats::new();
        stats.configure(
            DecoderId::FfmpegD3d11Va,
            "d3d11va",
            DecoderCaps::hardware(true, true),
        );
        stats.record_input();
        stats.record_decode(Duration::from_millis(2), DecoderId::FfmpegD3d11Va);
        stats.record_output();
        stats.record_fallback(DegradeReason::DeviceLost);
        let snap = stats.snapshot();
        assert_eq!(snap.decoder, "ffmpeg-d3d11va");
        assert_eq!(snap.decoder_path, "gpu");
        assert!(snap.hardware);
        assert_eq!(snap.fallback_count, 1);
        assert_eq!(snap.degrade_reason.as_deref(), Some("device-lost"));
        assert!(snap.summary().contains("p50="));
        // 快照可序列化为 JSON（诊断日志格式）。
        let json = serde_json::to_string(&snap).expect("serialize");
        assert!(json.contains("\"decodeP95Ms\""));
    }
}
