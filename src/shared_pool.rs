//! 64-shard bounded-FD handle pool for managing 1,000+ [`SharedVolume`] images
//! with zero global locks and busy-lease eviction protection.
//!
//! Uses a Second-Chance Clock eviction policy per cache-line-padded shard and
//! never holds more than one shard lock at a time. Evicted [`SharedVolume`]
//! instances are dropped outside shard locks, and any volume currently held by
//! a caller or carrying active read/write leases is always skipped.

use std::collections::VecDeque;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, RwLock};

use serde::{Deserialize, Serialize};

use crate::disk::DiskManagerError;
use crate::shared_lock::SharedDiskOptions;
use crate::shared_volume::SharedVolume;
use crate::{CachePadded, FxHashMap};

const NUM_POOL_SHARDS: usize = 64;

/// Configuration for [`SharedImagePool`].
#[derive(Debug, Clone, Copy)]
pub struct SharedPoolConfig {
    /// Maximum number of idle/open volume handles retained before Second-Chance
    /// eviction runs (clamped to `>= 1`). Default: `128`.
    pub max_open_volumes: usize,
    /// Default [`SharedDiskOptions`] applied when opening images through the pool.
    pub default_options: SharedDiskOptions,
}

impl Default for SharedPoolConfig {
    fn default() -> Self {
        Self {
            max_open_volumes: 128,
            default_options: SharedDiskOptions::default(),
        }
    }
}

/// Snapshot observability counters for [`SharedImagePool`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SharedPoolStats {
    pub open_volumes: usize,
    pub max_open_volumes: usize,
    pub hits: u64,
    pub misses: u64,
    pub evictions: u64,
    pub eviction_skipped_busy: u64,
}

type PoolKey = (PathBuf, bool);

struct PoolEntry {
    volume: SharedVolume,
    referenced: AtomicBool,
}

#[derive(Default)]
struct PoolShard {
    entries: FxHashMap<PoolKey, PoolEntry>,
    ring: VecDeque<PoolKey>,
}

struct SharedImagePoolInner {
    max_open_volumes: usize,
    default_options: SharedDiskOptions,
    shards: Box<[CachePadded<RwLock<PoolShard>>]>,
    open_count: CachePadded<AtomicUsize>,
    hits: CachePadded<AtomicU64>,
    misses: CachePadded<AtomicU64>,
    evictions: CachePadded<AtomicU64>,
    eviction_skipped_busy: CachePadded<AtomicU64>,
}

/// 64-shard, lock-free-hit-path bounded-FD handle pool for [`SharedVolume`].
#[derive(Clone)]
pub struct SharedImagePool {
    inner: Arc<SharedImagePoolInner>,
}

const _: () = {
    const fn assert_send_sync<T: Send + Sync>() {}
    assert_send_sync::<SharedImagePool>();
};

/// Pure Second-Chance Clock eviction step (shared with Kani proof).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum EvictDecision {
    SkipBusy,
    ClearAndRequeue,
    Evict,
}

#[inline]
const fn second_chance_decision(is_idle: bool, referenced: bool) -> EvictDecision {
    if !is_idle {
        EvictDecision::SkipBusy
    } else if referenced {
        EvictDecision::ClearAndRequeue
    } else {
        EvictDecision::Evict
    }
}

#[inline]
fn pool_shard_idx(path: &Path, read_only: bool) -> usize {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in path.as_os_str().as_encoded_bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    if read_only {
        h ^= 0x9E37_79B9_7F4A_7C15;
    }
    ((h >> 58) as usize) & (NUM_POOL_SHARDS - 1)
}

impl SharedImagePool {
    /// Creates a new [`SharedImagePool`] with the supplied configuration.
    pub fn new(config: SharedPoolConfig) -> Self {
        let mut shards = Vec::with_capacity(NUM_POOL_SHARDS);
        for _ in 0..NUM_POOL_SHARDS {
            shards.push(CachePadded::new(RwLock::new(PoolShard::default())));
        }
        Self {
            inner: Arc::new(SharedImagePoolInner {
                max_open_volumes: config.max_open_volumes.max(1),
                default_options: config.default_options,
                shards: shards.into_boxed_slice(),
                open_count: CachePadded::new(AtomicUsize::new(0)),
                hits: CachePadded::new(AtomicU64::new(0)),
                misses: CachePadded::new(AtomicU64::new(0)),
                evictions: CachePadded::new(AtomicU64::new(0)),
                eviction_skipped_busy: CachePadded::new(AtomicU64::new(0)),
            }),
        }
    }

    /// Creates a new [`SharedImagePool`] with default options and `max_open_volumes`.
    pub fn with_capacity(max_open_volumes: usize) -> Self {
        Self::new(SharedPoolConfig {
            max_open_volumes,
            ..Default::default()
        })
    }

    /// Returns a pooled read/write [`SharedVolume`] for `path`, opening it on a miss.
    pub fn get_or_open<P: AsRef<Path>>(&self, path: P) -> Result<SharedVolume, DiskManagerError> {
        self.get_or_open_inner(path.as_ref(), None, false)
    }

    /// Returns a pooled encrypted read/write [`SharedVolume`] for `path`.
    pub fn get_or_open_with_password<P: AsRef<Path>>(
        &self,
        path: P,
        password: &str,
    ) -> Result<SharedVolume, DiskManagerError> {
        self.get_or_open_inner(path.as_ref(), Some(password), false)
    }

    /// Returns a pooled shared read-only [`SharedVolume`] for `path`.
    pub fn get_or_open_read_only<P: AsRef<Path>>(
        &self,
        path: P,
    ) -> Result<SharedVolume, DiskManagerError> {
        self.get_or_open_inner(path.as_ref(), None, true)
    }

    /// Returns a pooled encrypted shared read-only [`SharedVolume`] for `path`.
    pub fn get_or_open_read_only_with_password<P: AsRef<Path>>(
        &self,
        path: P,
        password: &str,
    ) -> Result<SharedVolume, DiskManagerError> {
        self.get_or_open_inner(path.as_ref(), Some(password), true)
    }

    fn get_or_open_inner(
        &self,
        path: &Path,
        password: Option<&str>,
        read_only: bool,
    ) -> Result<SharedVolume, DiskManagerError> {
        let canon = crate::session::canonicalize_path(path);
        let key = (canon, read_only);
        let shard_idx = pool_shard_idx(&key.0, read_only);

        // Read-lock fast path: zero write contention on cache hits.
        {
            let shard = crate::read_unpoisoned(&self.inner.shards[shard_idx]);
            if let Some(entry) = shard.entries.get(&key) {
                entry.referenced.store(true, Ordering::Relaxed);
                self.inner.hits.fetch_add(1, Ordering::Relaxed);
                return Ok(entry.volume.clone());
            }
        }

        // Open outside any shard lock so unrelated images are never stalled.
        let opened = match (read_only, password) {
            (false, None) => SharedVolume::open(&key.0, self.inner.default_options)?,
            (false, Some(pwd)) => {
                SharedVolume::open_with_password(&key.0, pwd, self.inner.default_options)?
            }
            (true, None) => SharedVolume::open_read_only(&key.0, self.inner.default_options)?,
            (true, Some(pwd)) => SharedVolume::open_read_only_with_password(
                &key.0,
                pwd,
                self.inner.default_options,
            )?,
        };

        let result = {
            let mut shard = crate::write_unpoisoned(&self.inner.shards[shard_idx]);
            if let Some(existing) = shard.entries.get(&key) {
                // Lost a concurrent open race; reuse the canonical pooled entry.
                existing.referenced.store(true, Ordering::Relaxed);
                self.inner.hits.fetch_add(1, Ordering::Relaxed);
                let v = existing.volume.clone();
                drop(shard);
                drop(opened);
                return Ok(v);
            }
            let ret = opened.clone();
            shard.entries.insert(
                key.clone(),
                PoolEntry {
                    volume: opened,
                    referenced: AtomicBool::new(true),
                },
            );
            shard.ring.push_back(key);
            self.inner.open_count.fetch_add(1, Ordering::AcqRel);
            self.inner.misses.fetch_add(1, Ordering::Relaxed);
            ret
        };

        if self.inner.open_count.load(Ordering::Acquire) > self.inner.max_open_volumes {
            self.evict_over_capacity(shard_idx);
        }
        Ok(result)
    }

    fn evict_over_capacity(&self, start_shard: usize) {
        // Two passes: pass 0 gives referenced entries a second chance, pass 1 evicts them.
        // Never holds more than one shard lock at a time; drops evicted volumes outside locks.
        for _pass in 0..2 {
            if self.inner.open_count.load(Ordering::Acquire) <= self.inner.max_open_volumes {
                return;
            }
            for offset in 0..NUM_POOL_SHARDS {
                if self.inner.open_count.load(Ordering::Acquire) <= self.inner.max_open_volumes {
                    return;
                }
                let idx = (start_shard + offset) % NUM_POOL_SHARDS;
                let mut evicted_vols = Vec::new();
                {
                    let mut shard = crate::write_unpoisoned(&self.inner.shards[idx]);
                    let scan_limit = shard.ring.len();
                    for _ in 0..scan_limit {
                        if self.inner.open_count.load(Ordering::Acquire)
                            <= self.inner.max_open_volumes
                        {
                            break;
                        }
                        let Some(k) = shard.ring.pop_front() else {
                            break;
                        };
                        let Some(entry) = shard.entries.get(&k) else {
                            continue;
                        };
                        let is_idle = entry.volume.is_idle_for_eviction();
                        let was_ref = if is_idle {
                            entry.referenced.swap(false, Ordering::AcqRel)
                        } else {
                            false
                        };
                        match second_chance_decision(is_idle, was_ref) {
                            EvictDecision::SkipBusy => {
                                self.inner
                                    .eviction_skipped_busy
                                    .fetch_add(1, Ordering::Relaxed);
                                shard.ring.push_back(k);
                            }
                            EvictDecision::ClearAndRequeue => {
                                shard.ring.push_back(k);
                            }
                            EvictDecision::Evict => {
                                if let Some(removed) = shard.entries.remove(&k) {
                                    self.inner.open_count.fetch_sub(1, Ordering::AcqRel);
                                    self.inner.evictions.fetch_add(1, Ordering::Relaxed);
                                    evicted_vols.push(removed.volume);
                                }
                            }
                        }
                    }
                }
                drop(evicted_vols);
            }
        }
    }

    /// Sweeps all 64 shards one at a time and evicts every idle, unleased volume.
    pub fn evict_idle(&self) -> usize {
        let mut evicted_total = 0usize;
        for idx in 0..NUM_POOL_SHARDS {
            let mut evicted_vols = Vec::new();
            {
                let mut shard = crate::write_unpoisoned(&self.inner.shards[idx]);
                let scan_limit = shard.ring.len();
                for _ in 0..scan_limit {
                    let Some(k) = shard.ring.pop_front() else {
                        break;
                    };
                    let Some(entry) = shard.entries.get(&k) else {
                        continue;
                    };
                    if entry.volume.is_idle_for_eviction() {
                        if let Some(removed) = shard.entries.remove(&k) {
                            self.inner.open_count.fetch_sub(1, Ordering::AcqRel);
                            self.inner.evictions.fetch_add(1, Ordering::Relaxed);
                            evicted_vols.push(removed.volume);
                            evicted_total += 1;
                        }
                    } else {
                        self.inner
                            .eviction_skipped_busy
                            .fetch_add(1, Ordering::Relaxed);
                        shard.ring.push_back(k);
                    }
                }
            }
            drop(evicted_vols);
        }
        evicted_total
    }

    /// Removes `(path, read_only)` from the pool if present, returning `true` if removed.
    pub fn remove<P: AsRef<Path>>(&self, path: P, read_only: bool) -> bool {
        let canon = crate::session::canonicalize_path(path);
        let key = (canon, read_only);
        let idx = pool_shard_idx(&key.0, read_only);
        let removed = {
            let mut shard = crate::write_unpoisoned(&self.inner.shards[idx]);
            if let Some(entry) = shard.entries.remove(&key) {
                self.inner.open_count.fetch_sub(1, Ordering::AcqRel);
                Some(entry.volume)
            } else {
                None
            }
        };
        removed.is_some()
    }

    /// Current number of cached volume entries in the pool.
    #[inline]
    pub fn open_count(&self) -> usize {
        self.inner.open_count.load(Ordering::Acquire)
    }

    /// Configured soft capacity limit for retained volume handles.
    #[inline]
    pub fn max_open_volumes(&self) -> usize {
        self.inner.max_open_volumes
    }

    /// Returns a snapshot of pool hit/miss/eviction counters.
    #[inline]
    pub fn stats(&self) -> SharedPoolStats {
        SharedPoolStats {
            open_volumes: self.inner.open_count.load(Ordering::Acquire),
            max_open_volumes: self.inner.max_open_volumes,
            hits: self.inner.hits.load(Ordering::Relaxed),
            misses: self.inner.misses.load(Ordering::Relaxed),
            evictions: self.inner.evictions.load(Ordering::Relaxed),
            eviction_skipped_busy: self.inner.eviction_skipped_busy.load(Ordering::Relaxed),
        }
    }
}

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_shared_pool_second_chance_eviction_preserves_busy() {
        let mut present: [bool; 3] = [true, true, true];
        let is_busy: [bool; 3] = [kani::any(), kani::any(), kani::any()];
        let mut referenced: [bool; 3] = [kani::any(), kani::any(), kani::any()];
        let mut active_count: usize = 3;

        for step in 0..4usize {
            let idx = step % 3;
            if !present[idx] {
                continue;
            }
            let was_ref = if !is_busy[idx] {
                let r = referenced[idx];
                referenced[idx] = false;
                r
            } else {
                false
            };
            match second_chance_decision(!is_busy[idx], was_ref) {
                EvictDecision::SkipBusy => {
                    assert!(is_busy[idx]);
                }
                EvictDecision::ClearAndRequeue => {
                    assert!(!is_busy[idx] && !referenced[idx]);
                }
                EvictDecision::Evict => {
                    assert!(!is_busy[idx] && !was_ref);
                    present[idx] = false;
                    active_count -= 1;
                }
            }
        }

        let mut remaining = 0usize;
        for i in 0..3 {
            if is_busy[i] {
                // Busy slots must NEVER be evicted.
                assert!(present[i]);
            }
            if present[i] {
                remaining += 1;
            }
        }
        assert_eq!(remaining, active_count);
        kani::cover!(active_count < 3, "idle unreferenced slot evicted");
        kani::cover!(is_busy[0] && present[0], "busy slot preserved");
    }
}
