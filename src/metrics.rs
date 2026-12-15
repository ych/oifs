//! Built-in low-overhead runtime observability metrics and latency histograms.
//!
//! Uses cache-line padded atomic counters and a fixed 121-bucket power-of-2
//! HDR-style histogram (4 sub-buckets per binary decade, covering `[0..2^31) ns`
//! plus an overflow bucket) with zero external crate dependencies.

use crate::CachePadded;
use serde::{Deserialize, Serialize};
use std::fmt::Write as _;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Instant;

/// Number of histogram buckets in [`LatencyHistogram`].
///
/// - Buckets `0..4`: exact `0, 1, 2, 3` ns.
/// - Buckets `4..120`: `29` binary powers (`2^2 ..= 2^30`) × `4` linear sub-buckets
///   (`25%` relative precision across `[4 ns .. 2 GiB ns ≈ 2.15 s)`).
/// - Bucket `120`: overflow `>= 2^31` ns.
pub const LATENCY_BUCKETS: usize = 121;

/// Maps a duration in nanoseconds to its histogram bucket index in `0..LATENCY_BUCKETS`.
#[inline]
pub const fn latency_bucket_index(ns: u64) -> usize {
    if ns < 4 {
        return ns as usize;
    }
    let exp = 63 - ns.leading_zeros();
    if exp >= 31 {
        return LATENCY_BUCKETS - 1;
    }
    let sub = ((ns >> (exp - 2)) & 0b11) as usize;
    4 + ((exp - 2) as usize) * 4 + sub
}

/// Returns the inclusive upper bound (in nanoseconds) for `bucket` in `0..LATENCY_BUCKETS`.
#[inline]
pub const fn bucket_upper_bound_ns(bucket: usize) -> u64 {
    if bucket < 4 {
        return bucket as u64;
    }
    if bucket >= LATENCY_BUCKETS - 1 {
        return u64::MAX;
    }
    let rel = bucket - 4;
    let exp = (rel / 4) as u32 + 2;
    let sub = (rel % 4) as u64;
    let step = 1u64 << (exp - 2);
    let lo = (1u64 << exp) + sub * step;
    lo + step - 1
}

/// Snapshot summary statistics computed from a [`LatencyHistogram`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct LatencyStats {
    pub count: u64,
    pub sum_ns: u64,
    pub mean_ns: u64,
    pub p50_ns: u64,
    pub p95_ns: u64,
    pub p99_ns: u64,
    pub max_ns: u64,
}

/// Hit / miss / eviction counters for a single in-memory cache layer.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheMetrics {
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
}

impl CacheMetrics {
    /// Returns the cache hit ratio in `[0.0, 1.0]`, or `0.0` if no lookups occurred.
    #[inline]
    pub fn hit_rate(&self) -> f64 {
        let total = self.hits.saturating_add(self.misses);
        if total == 0 {
            0.0
        } else {
            self.hits as f64 / total as f64
        }
    }
}

/// Per-shard atomic hit/miss/eviction counters shared across `ShardedBlockCache` and `caches.rs`.
#[derive(Default)]
pub(crate) struct CacheShardCounters {
    pub(crate) hits: AtomicU64,
    pub(crate) misses: AtomicU64,
    pub(crate) evictions: AtomicU64,
}

impl CacheShardCounters {
    pub(crate) fn new_boxed(num_shards: usize) -> Box<[CachePadded<Self>]> {
        (0..num_shards)
            .map(|_| CachePadded::new(Self::default()))
            .collect::<Vec<_>>()
            .into_boxed_slice()
    }

    #[inline]
    pub(crate) fn record_hit(&self) {
        self.hits.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn record_miss(&self) {
        self.misses.fetch_add(1, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn record_eviction(&self) {
        self.evictions.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn snapshot_all(shards: &[CachePadded<Self>]) -> CacheMetrics {
        let mut out = CacheMetrics::default();
        for s in shards {
            out.hits = out.hits.saturating_add(s.hits.load(Ordering::Relaxed));
            out.misses = out.misses.saturating_add(s.misses.load(Ordering::Relaxed));
            out.evictions = out
                .evictions
                .saturating_add(s.evictions.load(Ordering::Relaxed));
        }
        out
    }

    pub(crate) fn reset_all(shards: &[CachePadded<Self>]) {
        for s in shards {
            s.hits.store(0, Ordering::Relaxed);
            s.misses.store(0, Ordering::Relaxed);
            s.evictions.store(0, Ordering::Relaxed);
        }
    }
}

/// Point-in-time snapshot of all runtime latency, I/O, WAL, and cache metrics.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct OifsMetricsSnapshot {
    pub enabled: bool,
    pub read: LatencyStats,
    pub write: LatencyStats,
    pub metadata: LatencyStats,
    pub lookup: LatencyStats,
    pub flush: LatencyStats,
    pub lock_wait: LatencyStats,
    pub storage_sync: LatencyStats,
    pub ipc_rtt: LatencyStats,
    pub bytes_read: u64,
    pub bytes_written: u64,
    pub wal_commits: u64,
    pub wal_checkpoints: u64,
    #[serde(default)]
    pub kv_compaction_read_bytes: u64,
    #[serde(default)]
    pub kv_compaction_written_bytes: u64,
    #[serde(default)]
    pub kv_user_written_bytes: u64,
    pub inode_cache: CacheMetrics,
    pub dir_cache: CacheMetrics,
    pub chunk_read_cache: CacheMetrics,
    pub decoded_blob_cache: CacheMetrics,
    pub metadata_block_cache: CacheMetrics,
    pub data_page_cache: CacheMetrics,
}

impl OifsMetricsSnapshot {
    /// Embedded KV write amplification factor:
    /// `(kv_user_written_bytes + kv_compaction_written_bytes) / kv_user_written_bytes`.
    /// Returns `0.0` when no KV user payload bytes have been written.
    #[inline]
    pub fn kv_write_amplification(&self) -> f64 {
        if self.kv_user_written_bytes == 0 {
            return 0.0;
        }
        let total = self
            .kv_user_written_bytes
            .saturating_add(self.kv_compaction_written_bytes);
        total as f64 / self.kv_user_written_bytes as f64
    }
    /// Renders this snapshot in Prometheus text exposition format (`0.0.4`).
    pub fn to_prometheus_text(&self) -> String {
        let mut out = String::with_capacity(2048);
        let _ = writeln!(
            out,
            "# HELP oifs_metrics_enabled Whether runtime metrics recording is enabled (1 or 0)."
        );
        let _ = writeln!(out, "# TYPE oifs_metrics_enabled gauge");
        let _ = writeln!(out, "oifs_metrics_enabled {}", u8::from(self.enabled));

        let _ = writeln!(out, "# HELP oifs_bytes_read_total Total logical bytes read.");
        let _ = writeln!(out, "# TYPE oifs_bytes_read_total counter");
        let _ = writeln!(out, "oifs_bytes_read_total {}", self.bytes_read);

        let _ = writeln!(
            out,
            "# HELP oifs_bytes_written_total Total logical bytes written."
        );
        let _ = writeln!(out, "# TYPE oifs_bytes_written_total counter");
        let _ = writeln!(out, "oifs_bytes_written_total {}", self.bytes_written);

        let _ = writeln!(out, "# HELP oifs_wal_commits_total Total WAL commits.");
        let _ = writeln!(out, "# TYPE oifs_wal_commits_total counter");
        let _ = writeln!(out, "oifs_wal_commits_total {}", self.wal_commits);

        let _ = writeln!(
            out,
            "# HELP oifs_wal_checkpoints_total Total WAL checkpoints."
        );
        let _ = writeln!(out, "# TYPE oifs_wal_checkpoints_total counter");
        let _ = writeln!(out, "oifs_wal_checkpoints_total {}", self.wal_checkpoints);

        let _ = writeln!(
            out,
            "# HELP oifs_kv_compaction_read_bytes_total Total bytes read during embedded KV compaction."
        );
        let _ = writeln!(out, "# TYPE oifs_kv_compaction_read_bytes_total counter");
        let _ = writeln!(
            out,
            "oifs_kv_compaction_read_bytes_total {}",
            self.kv_compaction_read_bytes
        );

        let _ = writeln!(
            out,
            "# HELP oifs_kv_compaction_written_bytes_total Total bytes written during embedded KV compaction."
        );
        let _ = writeln!(out, "# TYPE oifs_kv_compaction_written_bytes_total counter");
        let _ = writeln!(
            out,
            "oifs_kv_compaction_written_bytes_total {}",
            self.kv_compaction_written_bytes
        );

        let _ = writeln!(
            out,
            "# HELP oifs_kv_user_written_bytes_total Total user payload bytes written to embedded KV."
        );
        let _ = writeln!(out, "# TYPE oifs_kv_user_written_bytes_total counter");
        let _ = writeln!(
            out,
            "oifs_kv_user_written_bytes_total {}",
            self.kv_user_written_bytes
        );

        let _ = writeln!(
            out,
            "# HELP oifs_kv_write_amplification Embedded KV write amplification factor."
        );
        let _ = writeln!(out, "# TYPE oifs_kv_write_amplification gauge");
        let _ = writeln!(
            out,
            "oifs_kv_write_amplification {:.6}",
            self.kv_write_amplification()
        );

        let _ = writeln!(
            out,
            "# HELP oifs_op_latency_ns Operation latency quantiles in nanoseconds."
        );
        let _ = writeln!(out, "# TYPE oifs_op_latency_ns summary");
        let ops = [
            ("read", &self.read),
            ("write", &self.write),
            ("metadata", &self.metadata),
            ("lookup", &self.lookup),
            ("flush", &self.flush),
            ("lock_wait", &self.lock_wait),
            ("storage_sync", &self.storage_sync),
            ("ipc_rtt", &self.ipc_rtt),
        ];
        for (op, s) in ops {
            let _ = writeln!(
                out,
                "oifs_op_latency_ns{{op=\"{op}\",quantile=\"0.5\"}} {}",
                s.p50_ns
            );
            let _ = writeln!(
                out,
                "oifs_op_latency_ns{{op=\"{op}\",quantile=\"0.95\"}} {}",
                s.p95_ns
            );
            let _ = writeln!(
                out,
                "oifs_op_latency_ns{{op=\"{op}\",quantile=\"0.99\"}} {}",
                s.p99_ns
            );
            let _ = writeln!(out, "oifs_op_latency_ns_sum{{op=\"{op}\"}} {}", s.sum_ns);
            let _ = writeln!(out, "oifs_op_latency_ns_count{{op=\"{op}\"}} {}", s.count);
            let _ = writeln!(out, "oifs_op_latency_max_ns{{op=\"{op}\"}} {}", s.max_ns);
        }

        let caches = [
            ("inode", &self.inode_cache),
            ("dir", &self.dir_cache),
            ("chunk_read", &self.chunk_read_cache),
            ("decoded_blob", &self.decoded_blob_cache),
            ("metadata_block", &self.metadata_block_cache),
            ("data_page", &self.data_page_cache),
        ];
        let _ = writeln!(out, "# HELP oifs_cache_hits_total Total cache hits.");
        let _ = writeln!(out, "# TYPE oifs_cache_hits_total counter");
        for (name, c) in caches {
            let _ = writeln!(out, "oifs_cache_hits_total{{cache=\"{name}\"}} {}", c.hits);
        }
        let _ = writeln!(out, "# HELP oifs_cache_misses_total Total cache misses.");
        let _ = writeln!(out, "# TYPE oifs_cache_misses_total counter");
        for (name, c) in caches {
            let _ = writeln!(
                out,
                "oifs_cache_misses_total{{cache=\"{name}\"}} {}",
                c.misses
            );
        }
        let _ = writeln!(
            out,
            "# HELP oifs_cache_evictions_total Total cache evictions."
        );
        let _ = writeln!(out, "# TYPE oifs_cache_evictions_total counter");
        for (name, c) in caches {
            let _ = writeln!(
                out,
                "oifs_cache_evictions_total{{cache=\"{name}\"}} {}",
                c.evictions
            );
        }
        let _ = writeln!(out, "# HELP oifs_cache_hit_rate Cache hit ratio in [0, 1].");
        let _ = writeln!(out, "# TYPE oifs_cache_hit_rate gauge");
        for (name, c) in caches {
            let _ = writeln!(
                out,
                "oifs_cache_hit_rate{{cache=\"{name}\"}} {:.6}",
                c.hit_rate()
            );
        }
        out
    }
}

/// Computes `LatencyStats` deterministically from bucket counts, `sum_ns`, and `max_ns`.
pub(crate) fn compute_latency_stats(
    buckets: &[u64; LATENCY_BUCKETS],
    sum_ns: u64,
    max_ns: u64,
) -> LatencyStats {
    let mut total = 0u64;
    for &c in buckets.iter() {
        total = total.saturating_add(c);
    }
    if total == 0 {
        return LatencyStats::default();
    }

    let cap = max_ns.max(1);
    let quantile = |num: u64, den: u64| -> u64 {
        let target = total.saturating_mul(num).div_ceil(den).max(1);
        let mut cum = 0u64;
        for (idx, &c) in buckets.iter().enumerate() {
            if c == 0 {
                continue;
            }
            cum = cum.saturating_add(c);
            if cum >= target {
                return if idx >= LATENCY_BUCKETS - 1 {
                    cap
                } else {
                    bucket_upper_bound_ns(idx).min(cap)
                };
            }
        }
        cap
    };

    let p50 = quantile(50, 100);
    let p95 = quantile(95, 100).max(p50);
    let p99 = quantile(99, 100).max(p95);
    LatencyStats {
        count: total,
        sum_ns,
        mean_ns: sum_ns / total,
        p50_ns: p50,
        p95_ns: p95,
        p99_ns: p99,
        max_ns,
    }
}

/// Lock-free atomic HDR-style latency histogram.
pub(crate) struct LatencyHistogram {
    count: CachePadded<AtomicU64>,
    sum_ns: CachePadded<AtomicU64>,
    max_ns: CachePadded<AtomicU64>,
    buckets: Box<[AtomicU64; LATENCY_BUCKETS]>,
}

impl Default for LatencyHistogram {
    fn default() -> Self {
        Self::new()
    }
}

impl LatencyHistogram {
    pub(crate) fn new() -> Self {
        let buckets: Vec<AtomicU64> = (0..LATENCY_BUCKETS).map(|_| AtomicU64::new(0)).collect();
        let boxed: Box<[AtomicU64; LATENCY_BUCKETS]> = buckets
            .into_boxed_slice()
            .try_into()
            .expect("LATENCY_BUCKETS elements");
        Self {
            count: CachePadded::new(AtomicU64::new(0)),
            sum_ns: CachePadded::new(AtomicU64::new(0)),
            max_ns: CachePadded::new(AtomicU64::new(0)),
            buckets: boxed,
        }
    }

    #[inline]
    pub(crate) fn record(&self, duration_ns: u64) {
        let idx = latency_bucket_index(duration_ns);
        self.buckets[idx].fetch_add(1, Ordering::Relaxed);
        self.count.fetch_add(1, Ordering::Relaxed);
        self.sum_ns.fetch_add(duration_ns, Ordering::Relaxed);
        self.max_ns.fetch_max(duration_ns, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> LatencyStats {
        let mut counts = [0u64; LATENCY_BUCKETS];
        for (dst, src) in counts.iter_mut().zip(self.buckets.iter()) {
            *dst = src.load(Ordering::Relaxed);
        }
        let sum_ns = self.sum_ns.load(Ordering::Relaxed);
        let max_ns = self.max_ns.load(Ordering::Relaxed);
        compute_latency_stats(&counts, sum_ns, max_ns)
    }

    pub(crate) fn reset(&self) {
        for b in self.buckets.iter() {
            b.store(0, Ordering::Relaxed);
        }
        self.count.store(0, Ordering::Relaxed);
        self.sum_ns.store(0, Ordering::Relaxed);
        self.max_ns.store(0, Ordering::Relaxed);
    }
}

/// Core runtime observability state shared across a `DiskManager`.
pub(crate) struct DiskMetrics {
    enabled: CachePadded<AtomicBool>,
    pub(crate) read: LatencyHistogram,
    pub(crate) write: LatencyHistogram,
    pub(crate) metadata: LatencyHistogram,
    pub(crate) lookup: LatencyHistogram,
    pub(crate) flush: LatencyHistogram,
    pub(crate) lock_wait: LatencyHistogram,
    pub(crate) storage_sync: LatencyHistogram,
    pub(crate) ipc_rtt: LatencyHistogram,
    bytes_read: CachePadded<AtomicU64>,
    bytes_written: CachePadded<AtomicU64>,
    wal_commits: CachePadded<AtomicU64>,
    wal_checkpoints: CachePadded<AtomicU64>,
    kv_compaction_read_bytes: CachePadded<AtomicU64>,
    kv_compaction_written_bytes: CachePadded<AtomicU64>,
    kv_user_written_bytes: CachePadded<AtomicU64>,
}

impl Default for DiskMetrics {
    fn default() -> Self {
        Self::new()
    }
}

impl DiskMetrics {
    pub(crate) fn new() -> Self {
        Self {
            enabled: CachePadded::new(AtomicBool::new(true)),
            read: LatencyHistogram::new(),
            write: LatencyHistogram::new(),
            metadata: LatencyHistogram::new(),
            lookup: LatencyHistogram::new(),
            flush: LatencyHistogram::new(),
            lock_wait: LatencyHistogram::new(),
            storage_sync: LatencyHistogram::new(),
            ipc_rtt: LatencyHistogram::new(),
            bytes_read: CachePadded::new(AtomicU64::new(0)),
            bytes_written: CachePadded::new(AtomicU64::new(0)),
            wal_commits: CachePadded::new(AtomicU64::new(0)),
            wal_checkpoints: CachePadded::new(AtomicU64::new(0)),
            kv_compaction_read_bytes: CachePadded::new(AtomicU64::new(0)),
            kv_compaction_written_bytes: CachePadded::new(AtomicU64::new(0)),
            kv_user_written_bytes: CachePadded::new(AtomicU64::new(0)),
        }
    }

    #[inline]
    pub(crate) fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    #[inline]
    pub(crate) fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    #[inline]
    pub(crate) fn start_timer(&self) -> Option<Instant> {
        if self.is_enabled() {
            Some(Instant::now())
        } else {
            None
        }
    }

    #[inline]
    fn elapsed_ns(start: Instant) -> u64 {
        u64::try_from(start.elapsed().as_nanos()).unwrap_or(u64::MAX)
    }

    #[inline]
    pub(crate) fn record_read(&self, start: Option<Instant>, bytes: usize) {
        if let Some(t0) = start {
            self.read.record(Self::elapsed_ns(t0));
            if bytes > 0 {
                self.bytes_read.fetch_add(bytes as u64, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub(crate) fn record_write(&self, start: Option<Instant>, bytes: usize) {
        if let Some(t0) = start {
            self.write.record(Self::elapsed_ns(t0));
            if bytes > 0 {
                self.bytes_written
                    .fetch_add(bytes as u64, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub(crate) fn record_metadata(&self, start: Option<Instant>) {
        if let Some(t0) = start {
            self.metadata.record(Self::elapsed_ns(t0));
        }
    }

    #[inline]
    pub(crate) fn record_lookup(&self, start: Option<Instant>) {
        if let Some(t0) = start {
            self.lookup.record(Self::elapsed_ns(t0));
        }
    }

    #[inline]
    pub(crate) fn record_flush(&self, start: Option<Instant>) {
        if let Some(t0) = start {
            self.flush.record(Self::elapsed_ns(t0));
        }
    }

    #[inline]
    pub(crate) fn record_lock_wait(&self, start: Option<Instant>) {
        if let Some(t0) = start {
            self.lock_wait.record(Self::elapsed_ns(t0));
        }
    }

    #[inline]
    pub(crate) fn record_storage_sync(&self, start: Option<Instant>) {
        if let Some(t0) = start {
            self.storage_sync.record(Self::elapsed_ns(t0));
        }
    }

    #[inline]
    pub(crate) fn record_ipc_rtt(&self, start: Option<Instant>) {
        if let Some(t0) = start {
            self.ipc_rtt.record(Self::elapsed_ns(t0));
        }
    }

    #[inline]
    pub(crate) fn inc_wal_commit(&self) {
        if self.is_enabled() {
            self.wal_commits.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(crate) fn inc_wal_checkpoint(&self) {
        if self.is_enabled() {
            self.wal_checkpoints.fetch_add(1, Ordering::Relaxed);
        }
    }

    #[inline]
    pub(crate) fn record_kv_compaction_bytes(&self, read_bytes: u64, written_bytes: u64) {
        if self.is_enabled() {
            if read_bytes > 0 {
                self.kv_compaction_read_bytes
                    .fetch_add(read_bytes, Ordering::Relaxed);
            }
            if written_bytes > 0 {
                self.kv_compaction_written_bytes
                    .fetch_add(written_bytes, Ordering::Relaxed);
            }
        }
    }

    #[inline]
    pub(crate) fn record_kv_user_written_bytes(&self, bytes: u64) {
        if self.is_enabled() && bytes > 0 {
            self.kv_user_written_bytes
                .fetch_add(bytes, Ordering::Relaxed);
        }
    }

    pub(crate) fn base_snapshot(
        &self,
        inode_cache: CacheMetrics,
        dir_cache: CacheMetrics,
        chunk_read_cache: CacheMetrics,
        decoded_blob_cache: CacheMetrics,
        metadata_block_cache: CacheMetrics,
        data_page_cache: CacheMetrics,
    ) -> OifsMetricsSnapshot {
        OifsMetricsSnapshot {
            enabled: self.is_enabled(),
            read: self.read.snapshot(),
            write: self.write.snapshot(),
            metadata: self.metadata.snapshot(),
            lookup: self.lookup.snapshot(),
            flush: self.flush.snapshot(),
            lock_wait: self.lock_wait.snapshot(),
            storage_sync: self.storage_sync.snapshot(),
            ipc_rtt: self.ipc_rtt.snapshot(),
            bytes_read: self.bytes_read.load(Ordering::Relaxed),
            bytes_written: self.bytes_written.load(Ordering::Relaxed),
            wal_commits: self.wal_commits.load(Ordering::Relaxed),
            wal_checkpoints: self.wal_checkpoints.load(Ordering::Relaxed),
            kv_compaction_read_bytes: self.kv_compaction_read_bytes.load(Ordering::Relaxed),
            kv_compaction_written_bytes: self.kv_compaction_written_bytes.load(Ordering::Relaxed),
            kv_user_written_bytes: self.kv_user_written_bytes.load(Ordering::Relaxed),
            inode_cache,
            dir_cache,
            chunk_read_cache,
            decoded_blob_cache,
            metadata_block_cache,
            data_page_cache,
        }
    }

    pub(crate) fn reset(&self) {
        self.read.reset();
        self.write.reset();
        self.metadata.reset();
        self.lookup.reset();
        self.flush.reset();
        self.lock_wait.reset();
        self.storage_sync.reset();
        self.ipc_rtt.reset();
        self.bytes_read.store(0, Ordering::Relaxed);
        self.bytes_written.store(0, Ordering::Relaxed);
        self.wal_commits.store(0, Ordering::Relaxed);
        self.wal_checkpoints.store(0, Ordering::Relaxed);
        self.kv_compaction_read_bytes.store(0, Ordering::Relaxed);
        self.kv_compaction_written_bytes.store(0, Ordering::Relaxed);
        self.kv_user_written_bytes.store(0, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_latency_histogram_quantiles_and_reset() {
        let hist = LatencyHistogram::new();
        assert_eq!(hist.snapshot(), LatencyStats::default());

        for ns in [100u64, 500, 1_000, 5_000, 50_000, 500_000, 5_000_000] {
            hist.record(ns);
        }
        let s = hist.snapshot();
        assert_eq!(s.count, 7);
        assert_eq!(s.max_ns, 5_000_000);
        assert!(s.p50_ns <= s.p95_ns);
        assert!(s.p95_ns <= s.p99_ns);
        assert!(s.p99_ns <= s.max_ns);
        assert!(s.mean_ns > 0);

        hist.reset();
        assert_eq!(hist.snapshot(), LatencyStats::default());
    }

    #[test]
    fn test_cache_metrics_hit_rate_and_prometheus() {
        let c = CacheMetrics {
            hits: 3,
            misses: 1,
            evictions: 2,
        };
        assert!((c.hit_rate() - 0.75).abs() < 1e-9);
        assert_eq!(CacheMetrics::default().hit_rate(), 0.0);

        let snap = OifsMetricsSnapshot {
            enabled: true,
            bytes_read: 4096,
            kv_compaction_read_bytes: 2048,
            kv_compaction_written_bytes: 1500,
            kv_user_written_bytes: 1000,
            inode_cache: c,
            lock_wait: LatencyStats {
                count: 1,
                sum_ns: 2_000,
                mean_ns: 2_000,
                p50_ns: 2_000,
                p95_ns: 2_000,
                p99_ns: 2_000,
                max_ns: 2_000,
            },
            storage_sync: LatencyStats {
                count: 1,
                sum_ns: 3_000,
                mean_ns: 3_000,
                p50_ns: 3_000,
                p95_ns: 3_000,
                p99_ns: 3_000,
                max_ns: 3_000,
            },
            ipc_rtt: LatencyStats {
                count: 1,
                sum_ns: 4_000,
                mean_ns: 4_000,
                p50_ns: 4_000,
                p95_ns: 4_000,
                p99_ns: 4_000,
                max_ns: 4_000,
            },
            ..Default::default()
        };
        let prom = snap.to_prometheus_text();
        assert!(prom.contains("oifs_bytes_read_total 4096"));
        assert!(prom.contains("oifs_cache_hits_total{cache=\"inode\"} 3"));
        assert!(prom.contains("oifs_op_latency_ns{op=\"read\",quantile=\"0.99\"}"));
        assert!(prom.contains("oifs_op_latency_ns{op=\"lock_wait\",quantile=\"0.99\"}"));
        assert!(prom.contains("oifs_op_latency_ns{op=\"storage_sync\",quantile=\"0.99\"}"));
        assert!(prom.contains("oifs_op_latency_ns{op=\"ipc_rtt\",quantile=\"0.99\"}"));
        assert!((snap.kv_write_amplification() - 2.5).abs() < 1e-9);
        assert_eq!(
            OifsMetricsSnapshot::default().kv_write_amplification(),
            0.0
        );
        assert!(prom.contains("oifs_kv_compaction_read_bytes_total 2048"));
        assert!(prom.contains("oifs_kv_compaction_written_bytes_total 1500"));
        assert!(prom.contains("oifs_kv_user_written_bytes_total 1000"));
        assert!(prom.contains("oifs_kv_write_amplification 2.500000"));

        let dm = DiskMetrics::new();
        let t0 = dm.start_timer();
        dm.record_lock_wait(t0);
        dm.record_storage_sync(t0);
        dm.record_ipc_rtt(t0);
        dm.record_kv_compaction_bytes(300, 500);
        dm.record_kv_user_written_bytes(250);
        let s1 = dm.base_snapshot(
            CacheMetrics::default(),
            CacheMetrics::default(),
            CacheMetrics::default(),
            CacheMetrics::default(),
            CacheMetrics::default(),
            CacheMetrics::default(),
        );
        assert_eq!(s1.lock_wait.count, 1);
        assert_eq!(s1.storage_sync.count, 1);
        assert_eq!(s1.ipc_rtt.count, 1);
        assert_eq!(s1.kv_compaction_read_bytes, 300);
        assert_eq!(s1.kv_compaction_written_bytes, 500);
        assert_eq!(s1.kv_user_written_bytes, 250);
        dm.reset();
        let s2 = dm.base_snapshot(
            CacheMetrics::default(),
            CacheMetrics::default(),
            CacheMetrics::default(),
            CacheMetrics::default(),
            CacheMetrics::default(),
            CacheMetrics::default(),
        );
        assert_eq!(s2.lock_wait.count, 0);
        assert_eq!(s2.storage_sync.count, 0);
        assert_eq!(s2.ipc_rtt.count, 0);
        assert_eq!(s2.kv_compaction_read_bytes, 0);
        assert_eq!(s2.kv_compaction_written_bytes, 0);
        assert_eq!(s2.kv_user_written_bytes, 0);
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    fn proof_latency_bucket_bounds_and_monotonicity() {
        let a: u64 = kani::any();
        let b: u64 = kani::any();
        kani::assume(a <= b);

        let ia = latency_bucket_index(a);
        let ib = latency_bucket_index(b);
        assert!(ia < LATENCY_BUCKETS);
        assert!(ib < LATENCY_BUCKETS);
        assert!(ia <= ib);
        assert!(a <= bucket_upper_bound_ns(ia));
        assert!(b <= bucket_upper_bound_ns(ib));
    }

    #[kani::proof]
    fn proof_latency_quantiles_monotonic_and_bounded() {
        let mut counts = [0u64; LATENCY_BUCKETS];
        let b0: usize = kani::any();
        let b1: usize = kani::any();
        let b2: usize = kani::any();
        kani::assume(b0 < LATENCY_BUCKETS && b1 < LATENCY_BUCKETS && b2 < LATENCY_BUCKETS);
        let c0: u64 = kani::any();
        let c1: u64 = kani::any();
        let c2: u64 = kani::any();
        kani::assume(c0 <= 1_000_000 && c1 <= 1_000_000 && c2 <= 1_000_000);
        counts[b0] = counts[b0].saturating_add(c0);
        counts[b1] = counts[b1].saturating_add(c1);
        counts[b2] = counts[b2].saturating_add(c2);

        let sum_ns: u64 = kani::any();
        let max_ns: u64 = kani::any();
        kani::assume(max_ns > 0);
        let stats = compute_latency_stats(&counts, sum_ns, max_ns);
        if stats.count > 0 {
            assert!(stats.p50_ns <= stats.p95_ns);
            assert!(stats.p95_ns <= stats.p99_ns);
            assert!(stats.p99_ns <= stats.max_ns);
        }
    }
}
