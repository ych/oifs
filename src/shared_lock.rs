//! Cross-platform, sharded byte-range locking and volume coordination for
//! daemonless shared-disk multi-process / multi-threaded access.
//!
//! Designed for Local FS, NFSv3/v4, and Lustre with zero sidecar files:
//! - Lock granularity is narrowed to **256-byte inode slots** (Level 1) and the
//!   **bitmap + WAL region** (Level 2). Reading or writing distinct files never
//!   shares a kernel byte-range lock or an in-process shard mutex.
//! - Same-process reader locks are reference-counted per inode inside a 64-shard
//!   `InodeLeaseTable` so releasing one thread's reader never prematurely drops
//!   another thread's `F_OFD_SETLK` / `F_SETLK` lock.
//! - Non-readonly write leases enforce strict single-thread and single-process
//!   exclusivity per inode (`has_writer` in-process + `F_WRLCK` in the kernel).
//! - One canonical lock descriptor per `(st_dev, st_ino)` is retained in a
//!   64-shard `ProcessVolumeRegistry` so POSIX `F_SETLK` fallback (and macOS/BSD)
//!   never suffers accidental lock loss on unrelated `close(2)` calls.

use std::fs::{File, OpenOptions};
use std::io;
use std::os::unix::fs::MetadataExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex, OnceLock, RwLock, Weak};
use std::time::{Duration, Instant};

use crate::disk::{AutoGrowConfig, DiskManagerError, DurabilityMode};
use crate::inode_format::INODE_SLOT_SIZE;
use crate::superblock::SuperBlock;
use crate::{BLOCK_SIZE, CachePadded, FxHashMap};

/// Number of cache-line-padded shards for both the per-volume inode lease table
/// and the process-wide `(st_dev, st_ino)` volume registry.
const NUM_LOCK_SHARDS: usize = 64;

/// Cache-coherence strategy used when releasing write locks and checking reads.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SharedCoherenceMode {
    /// Automatically detect network filesystems (NFS / Lustre / SMB) via `fstatfs`
    /// and select [`EffectiveCoherence::NetworkStrict`] for them, or
    /// [`EffectiveCoherence::LocalFast`] for local filesystems.
    #[default]
    Auto,
    /// Rely on the local OS unified page cache (no mandatory `fdatasync` on unlock).
    LocalFast,
    /// Flush dirty writes to the server / OST via `sync_data()` before releasing any
    /// write lock so remote nodes always observe committed bytes.
    NetworkStrict,
}

/// Resolved coherence policy after filesystem detection.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EffectiveCoherence {
    LocalFast,
    NetworkStrict,
}

/// Behavior when a caller requests a write lease on an inode already held for
/// writing by another thread or process.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum OpenWriteBehavior {
    /// Return [`DiskManagerError::AlreadyOpenForWrite`] immediately.
    #[default]
    FailFastBusy,
    /// Wait up to [`SharedDiskOptions::lock_timeout`] for the existing writer to release.
    WaitTimeout,
}

/// Directory traversal strategy for path lookups inside a shared volume.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum PathWalkMode {
    /// Optimistic lock-free lookup validated against each directory's on-disk CRC32C
    /// and persistent `generation` counter; falls back to a brief shared lock on miss
    /// or mismatch. Avoids root-directory lock contention across unrelated files.
    #[default]
    OptimisticGeneration,
    /// Acquire a brief shared byte-range lock on each directory inode during traversal.
    StrictLockedWalk,
}

/// Configuration options for opening or creating a shared volume.
#[derive(Debug, Clone, Copy)]
pub struct SharedDiskOptions {
    /// Cache-coherence mode (auto-detects NFS / Lustre by default).
    pub coherence: SharedCoherenceMode,
    /// Contention handling when opening an inode already open for writing.
    pub open_write_behavior: OpenWriteBehavior,
    /// Directory path resolution mode.
    pub path_walk_mode: PathWalkMode,
    /// Maximum time to wait for a byte-range lock when blocking is allowed.
    pub lock_timeout: Duration,
    /// Durability policy applied on commits (`DurabilityMode::RangeAsync` is rejected).
    pub durability: DurabilityMode,
    /// Optional automatic in-place growth configuration (disabled by default).
    pub auto_grow: AutoGrowConfig,
    /// On Linux in `NetworkStrict` mode, issue `posix_fadvise(POSIX_FADV_DONTNEED)` when
    /// an inode's on-disk `generation` advances (mitigates NFSv3 1-second `mtime` aliasing).
    pub fadvise_dontneed_on_stale: bool,
}

impl Default for SharedDiskOptions {
    fn default() -> Self {
        Self {
            coherence: SharedCoherenceMode::Auto,
            open_write_behavior: OpenWriteBehavior::FailFastBusy,
            path_walk_mode: PathWalkMode::OptimisticGeneration,
            lock_timeout: Duration::from_secs(10),
            durability: DurabilityMode::Lazy,
            auto_grow: AutoGrowConfig::default(),
            fadvise_dontneed_on_stale: false,
        }
    }
}

/// Non-empty physical byte range `[start, start + len)` within an image file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ByteRange {
    pub(crate) start: u64,
    pub(crate) len: u64,
}

impl ByteRange {
    #[cfg(kani)]
    #[inline]
    pub(crate) const fn end(self) -> Option<u64> {
        self.start.checked_add(self.len)
    }

    #[cfg(kani)]
    #[inline]
    pub(crate) fn overlaps(self, other: Self) -> bool {
        match (self.end(), other.end()) {
            (Some(a_end), Some(b_end)) => self.start < b_end && other.start < a_end,
            _ => true,
        }
    }
}

/// Level 1 byte-range lock covering exactly one 256-byte on-disk inode slot.
#[inline]
pub(crate) fn inode_slot_lock_range(sb: &SuperBlock, inode_id: u64) -> Option<ByteRange> {
    if inode_id >= sb.usable_inode_count() {
        return None;
    }
    let table_off = sb.inode_table_block.checked_mul(BLOCK_SIZE as u64)?;
    let slot_off = inode_id.checked_mul(INODE_SLOT_SIZE as u64)?;
    let start = table_off.checked_add(slot_off)?;
    let len = INODE_SLOT_SIZE as u64;
    let end = start.checked_add(len)?;
    let data_off = sb.data_block_start.checked_mul(BLOCK_SIZE as u64)?;
    if end > data_off {
        return None;
    }
    Some(ByteRange { start, len })
}

/// Level 2 byte-range lock covering the inode bitmap, data bitmap, and WAL region
/// `[inode_bitmap_block * 4096, inode_table_block * 4096)`.
#[inline]
pub(crate) fn alloc_wal_lock_range(sb: &SuperBlock) -> Option<ByteRange> {
    if sb.inode_table_block <= sb.inode_bitmap_block {
        return None;
    }
    let start = sb.inode_bitmap_block.checked_mul(BLOCK_SIZE as u64)?;
    let end = sb.inode_table_block.checked_mul(BLOCK_SIZE as u64)?;
    let len = end.checked_sub(start)?;
    if len == 0 {
        return None;
    }
    Some(ByteRange { start, len })
}

/// Full-metadata recovery lock covering Block 0 through the end of the inode table
/// `[0, data_block_start * 4096)`.
#[inline]
pub(crate) fn recovery_lock_range(sb: &SuperBlock) -> Option<ByteRange> {
    if sb.data_block_start == 0 {
        return None;
    }
    let len = sb.data_block_start.checked_mul(BLOCK_SIZE as u64)?;
    Some(ByteRange { start: 0, len })
}

/// Sorts and deduplicates `ids` in place into strictly ascending order.
///
/// Multi-inode operations (`remove`, `rename`) always acquire Level 1 locks in
/// this canonical order to prevent deadlocks across threads and processes.
#[inline]
pub(crate) fn sort_dedup_inode_ids(ids: &mut [u64]) -> usize {
    let n = ids.len();
    if n <= 1 {
        return n;
    }
    // Insertion sort: arrays are tiny (2..=4 inode IDs) and CBMC unwinds cleanly.
    for i in 1..n {
        let key = ids[i];
        let mut j = i;
        while j > 0 && ids[j - 1] > key {
            ids[j] = ids[j - 1];
            j -= 1;
        }
        ids[j] = key;
    }
    let mut out = 1usize;
    for i in 1..n {
        if ids[i] != ids[out - 1] {
            ids[out] = ids[i];
            out += 1;
        }
    }
    out
}

/// Resolves the effective cache-coherence mode from user policy and `fstatfs`.
#[inline]
pub(crate) const fn resolve_coherence(
    mode: SharedCoherenceMode,
    is_network_fs: bool,
) -> EffectiveCoherence {
    match mode {
        SharedCoherenceMode::Auto => {
            if is_network_fs {
                EffectiveCoherence::NetworkStrict
            } else {
                EffectiveCoherence::LocalFast
            }
        }
        SharedCoherenceMode::LocalFast => EffectiveCoherence::LocalFast,
        SharedCoherenceMode::NetworkStrict => EffectiveCoherence::NetworkStrict,
    }
}

/// Detects whether `file` resides on a network / clustered filesystem (NFS, Lustre, SMB).
pub(crate) fn detect_network_fs(file: &File) -> bool {
    #[cfg(target_os = "linux")]
    {
        // SAFETY: `statfs` is a plain C struct; zero initialization is valid.
        let mut st = unsafe { std::mem::zeroed::<libc::statfs>() };
        let rc = unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) };
        if rc != 0 {
            return false;
        }
        let f_type = st.f_type as u64;
        // NFS_SUPER_MAGIC (0x6969), LL_SUPER_MAGIC (Lustre, 0x0bd00bd0), SMB2/CIFS (0xFF534D42)
        matches!(f_type, 0x6969 | 0x0bd0_0bd0 | 0xFF53_4D42)
    }
    #[cfg(any(target_os = "macos", target_os = "freebsd"))]
    {
        // SAFETY: `statfs` is a plain C struct; zero initialization is valid.
        let mut st = unsafe { std::mem::zeroed::<libc::statfs>() };
        let rc = unsafe { libc::fstatfs(file.as_raw_fd(), &mut st) };
        if rc != 0 {
            return false;
        }
        let name = unsafe { std::ffi::CStr::from_ptr(st.f_fstypename.as_ptr()) }
            .to_string_lossy()
            .to_ascii_lowercase();
        name.starts_with("nfs") || name.starts_with("smbfs") || name.starts_with("lustre")
    }
    #[cfg(not(any(target_os = "linux", target_os = "macos", target_os = "freebsd")))]
    {
        let _ = file;
        false
    }
}

#[inline]
fn is_contention_errno(err: &io::Error) -> bool {
    matches!(
        err.raw_os_error(),
        Some(libc::EAGAIN) | Some(libc::EACCES)
    ) || err.kind() == io::ErrorKind::WouldBlock
}

/// Attempts a single non-blocking byte-range lock (`F_RDLCK`, `F_WRLCK`, or `F_UNLCK`).
///
/// Returns `Ok(true)` when acquired/unlocked, `Ok(false)` when contended by another
/// holder, or `Err(e)` for unsupported/fatal locking failures (fail-loud).
fn try_lock_range_raw(file: &File, lock_type: libc::c_short, range: ByteRange) -> io::Result<bool> {
    let start = i64::try_from(range.start)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "lock offset exceeds i64"))?;
    let len = i64::try_from(range.len)
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "lock length exceeds i64"))?;

    #[cfg(target_os = "linux")]
    {
        // SAFETY: `flock` is a plain C struct; `l_pid` must be 0 for `F_OFD_SETLK`.
        let mut lock = unsafe { std::mem::zeroed::<libc::flock>() };
        lock.l_type = lock_type;
        lock.l_whence = libc::SEEK_SET as _;
        lock.l_start = start as libc::off_t;
        lock.l_len = len as libc::off_t;
        lock.l_pid = 0;
        loop {
            let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_OFD_SETLK, &lock) };
            if rc != -1 {
                return Ok(true);
            }
            let err = io::Error::last_os_error();
            if err.kind() == io::ErrorKind::Interrupted {
                continue;
            }
            if is_contention_errno(&err) {
                return Ok(false);
            }
            if err.raw_os_error() == Some(libc::EINVAL) {
                // Fall back to POSIX `F_SETLK` (safe because `VolumeLockCoord` retains
                // one canonical lock FD per `(st_dev, st_ino)`).
                break;
            }
            return Err(err);
        }
    }

    // SAFETY: `flock` is a plain C struct; zero initialization is valid.
    let mut lock = unsafe { std::mem::zeroed::<libc::flock>() };
    lock.l_type = lock_type;
    lock.l_whence = libc::SEEK_SET as _;
    lock.l_start = start as libc::off_t;
    lock.l_len = len as libc::off_t;
    loop {
        let rc = unsafe { libc::fcntl(file.as_raw_fd(), libc::F_SETLK, &lock) };
        if rc != -1 {
            return Ok(true);
        }
        let err = io::Error::last_os_error();
        if err.kind() == io::ErrorKind::Interrupted {
            continue;
        }
        if is_contention_errno(&err) {
            return Ok(false);
        }
        return Err(err);
    }
}

#[inline]
fn unlock_range_raw(file: &File, range: ByteRange) {
    let _ = try_lock_range_raw(file, libc::F_UNLCK as _, range);
}

fn lock_range_with_deadline(
    file: &File,
    lock_type: libc::c_short,
    range: ByteRange,
    deadline: Option<Instant>,
    op_name: &'static str,
    busy_as_inode: Option<u64>,
) -> Result<(), DiskManagerError> {
    let mut backoff_us: u64 = 50;
    loop {
        match try_lock_range_raw(file, lock_type, range) {
            Ok(true) => return Ok(()),
            Ok(false) => {
                let Some(dl) = deadline else {
                    return if let Some(inode_id) = busy_as_inode {
                        Err(DiskManagerError::AlreadyOpenForWrite { inode_id })
                    } else {
                        Err(DiskManagerError::LockTimeout { op: op_name })
                    };
                };
                let now = Instant::now();
                if now >= dl {
                    return if let Some(inode_id) = busy_as_inode {
                        Err(DiskManagerError::AlreadyOpenForWrite { inode_id })
                    } else {
                        Err(DiskManagerError::LockTimeout { op: op_name })
                    };
                }
                let remaining = dl.saturating_duration_since(now);
                let sleep_dur = Duration::from_micros(backoff_us).min(remaining);
                std::thread::sleep(sleep_dur);
                backoff_us = (backoff_us.saturating_mul(2)).min(5_000);
            }
            Err(e) => return Err(DiskManagerError::Locking(e)),
        }
    }
}

/// Performs a fail-loud startup probe verifying that the underlying filesystem
/// supports POSIX byte-range locks (rejects e.g. Lustre `noflock` or broken NLM).
pub(crate) fn probe_byte_range_locking(
    file: &File,
    probe_range: ByteRange,
) -> Result<(), DiskManagerError> {
    match try_lock_range_raw(file, libc::F_RDLCK as _, probe_range) {
        Ok(true) => {
            unlock_range_raw(file, probe_range);
            Ok(())
        }
        Ok(false) => {
            // Contended means the kernel / server actively enforces byte-range locks.
            Ok(())
        }
        Err(e) => Err(DiskManagerError::Locking(io::Error::new(
            e.kind(),
            format!(
                "Filesystem does not support byte-range locking required for shared volumes (e.g. check NFS lockd/NLM or Lustre flock mount option): {e}"
            ),
        ))),
    }
}

// -----------------------------------------------------------------------------
// In-process sharded lease state machine (verified by Kani)
// -----------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct InodeLeaseState {
    readers: u32,
    has_writer: bool,
    kernel_busy: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadBeginStep {
    /// Another thread holds a writer or is performing a `0->1` / `1->0` kernel transition.
    Wait,
    /// Shared kernel lock is already held by another thread in this process (0 syscalls).
    Reused,
    /// Caller is the first reader and must acquire the kernel `F_RDLCK` outside the shard mutex.
    AcquireKernel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ReadReleaseStep {
    /// Caller must wait for an in-flight kernel transition before releasing.
    Wait,
    /// Other readers remain active in this process (0 syscalls).
    ReleasedLocal,
    /// Caller is the last reader and must drop the kernel `F_RDLCK` outside the shard mutex.
    ReleaseKernel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WriteBeginStep {
    /// Another writer, reader, or kernel transition is active.
    Busy,
    /// Caller reserved the in-process writer slot and must acquire kernel `F_WRLCK`.
    AcquireKernel,
}

impl InodeLeaseState {
    #[inline]
    fn is_idle(self) -> bool {
        self.readers == 0 && !self.has_writer && !self.kernel_busy
    }

    #[inline]
    fn try_begin_read(&mut self) -> ReadBeginStep {
        if self.has_writer || self.kernel_busy {
            return ReadBeginStep::Wait;
        }
        if self.readers > 0 {
            if let Some(next) = self.readers.checked_add(1) {
                self.readers = next;
                return ReadBeginStep::Reused;
            }
            return ReadBeginStep::Wait;
        }
        self.kernel_busy = true;
        ReadBeginStep::AcquireKernel
    }

    #[inline]
    fn finish_begin_read(&mut self, ok: bool) {
        debug_assert!(self.kernel_busy);
        self.kernel_busy = false;
        if ok {
            self.readers = 1;
        }
    }

    #[inline]
    fn try_begin_read_release(&mut self) -> ReadReleaseStep {
        if self.kernel_busy {
            return ReadReleaseStep::Wait;
        }
        debug_assert!(self.readers > 0);
        if self.readers > 1 {
            self.readers -= 1;
            return ReadReleaseStep::ReleasedLocal;
        }
        self.readers = 0;
        self.kernel_busy = true;
        ReadReleaseStep::ReleaseKernel
    }

    #[inline]
    fn finish_read_release(&mut self) {
        debug_assert!(self.kernel_busy);
        self.kernel_busy = false;
    }

    #[inline]
    fn try_begin_write(&mut self) -> WriteBeginStep {
        if self.has_writer || self.readers > 0 || self.kernel_busy {
            return WriteBeginStep::Busy;
        }
        self.has_writer = true;
        WriteBeginStep::AcquireKernel
    }

    #[inline]
    fn finish_write_release(&mut self) {
        debug_assert!(self.has_writer);
        self.has_writer = false;
    }
}

#[derive(Default)]
struct InodeLeaseEntry {
    state: InodeLeaseState,
    /// The exact `Arc<File>` on which the active `0->1` reader lock was taken.
    rd_file: Option<Arc<File>>,
}

struct InodeLeaseShard {
    map: Mutex<FxHashMap<u64, InodeLeaseEntry>>,
    cv: Condvar,
}

impl InodeLeaseShard {
    fn new() -> Self {
        Self {
            map: Mutex::new(FxHashMap::default()),
            cv: Condvar::new(),
        }
    }
}

#[inline]
fn hash_u64_shard(val: u64) -> usize {
    let h = val.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    ((h >> 58) as usize) & (NUM_LOCK_SHARDS - 1)
}

#[inline]
fn hash_dev_ino_shard(dev: u64, ino: u64) -> usize {
    let h = dev
        .wrapping_mul(0x9E37_79B9_7F4A_7C15)
        .wrapping_add(ino.wrapping_mul(0x517C_C1B7_2722_0A95));
    ((h >> 58) as usize) & (NUM_LOCK_SHARDS - 1)
}

/// Process-wide per-`(st_dev, st_ino)` coordinator shared by all `SharedVolume`
/// instances referencing the same underlying image file.
pub(crate) struct VolumeLockCoord {
    key: (u64, u64),
    lock_file: RwLock<Arc<File>>,
    is_writable: AtomicBool,
    /// Retains previously used descriptors (e.g. upgraded from `O_RDONLY` to `O_RDWR`)
    /// so no FD to this inode is ever closed while byte-range locks may be active.
    parked_files: Mutex<Vec<Arc<File>>>,
    leases: Box<[CachePadded<InodeLeaseShard>]>,
    alloc_wal_mutex: Mutex<()>,
    recovery_mutex: Mutex<()>,
    /// Tracks active RAII leases (`InodeReadLease`, `InodeWriteLease`, `AllocWalLease`,
    /// `RecoveryLease`) so `SharedImagePool` never evicts a leased volume.
    active_leases: AtomicUsize,
}

type RegistryShard = CachePadded<Mutex<FxHashMap<(u64, u64), Weak<VolumeLockCoord>>>>;

fn process_volume_registry() -> &'static [RegistryShard; NUM_LOCK_SHARDS] {
    static REGISTRY: OnceLock<Box<[RegistryShard; NUM_LOCK_SHARDS]>> = OnceLock::new();
    REGISTRY.get_or_init(|| {
        let mut v = Vec::with_capacity(NUM_LOCK_SHARDS);
        for _ in 0..NUM_LOCK_SHARDS {
            v.push(CachePadded::new(Mutex::new(FxHashMap::default())));
        }
        v.into_boxed_slice()
            .try_into()
            .unwrap_or_else(|_| unreachable!("exact 64 shards"))
    })
}

impl VolumeLockCoord {
    fn new(key: (u64, u64), file: File, writable: bool) -> Self {
        let mut leases = Vec::with_capacity(NUM_LOCK_SHARDS);
        for _ in 0..NUM_LOCK_SHARDS {
            leases.push(CachePadded::new(InodeLeaseShard::new()));
        }
        Self {
            key,
            lock_file: RwLock::new(Arc::new(file)),
            is_writable: AtomicBool::new(writable),
            parked_files: Mutex::new(Vec::new()),
            leases: leases.into_boxed_slice(),
            alloc_wal_mutex: Mutex::new(()),
            recovery_mutex: Mutex::new(()),
            active_leases: AtomicUsize::new(0),
        }
    }

    /// Acquires or reuses the canonical `VolumeLockCoord` for `path`, upgrading its
    /// retained FD to `O_RDWR` when `writable` is `true`.
    pub(crate) fn open_or_get(path: &Path, writable: bool) -> Result<Arc<Self>, DiskManagerError> {
        let file = open_image_fd(path, writable)?;
        let meta = file.metadata()?;
        let key = (meta.dev(), meta.ino());
        let shard = &process_volume_registry()[hash_dev_ino_shard(key.0, key.1)];
        let mut guard = crate::lock_unpoisoned(shard);
        if let Some(weak) = guard.get(&key)
            && let Some(existing) = weak.upgrade()
        {
            drop(guard);
            if writable && !existing.is_writable.load(Ordering::Acquire) {
                let mut lf = crate::write_unpoisoned(&existing.lock_file);
                if !existing.is_writable.load(Ordering::Acquire) {
                    let old_file = std::mem::replace(&mut *lf, Arc::new(file));
                    crate::lock_unpoisoned(&existing.parked_files).push(old_file);
                    existing.is_writable.store(true, Ordering::Release);
                } else {
                    crate::lock_unpoisoned(&existing.parked_files).push(Arc::new(file));
                }
            } else {
                // Keep unused FD parked rather than closing if another thread holds `F_SETLK`?
                // Actually it was just opened and never locked; closing an unopened FD on
                // POSIX *still* drops `F_SETLK` locks held by this PID for `(dev, ino)`!
                // Parking only when upgrading or simply returning without closing until idle
                // prevents any accidental drop.
                crate::lock_unpoisoned(&existing.parked_files).push(Arc::new(file));
            }
            return Ok(existing);
        }
        let coord = Arc::new(Self::new(key, file, writable));
        guard.insert(key, Arc::downgrade(&coord));
        Ok(coord)
    }

    #[inline]
    pub(crate) fn file_arc(&self) -> Arc<File> {
        crate::read_unpoisoned(&self.lock_file).clone()
    }

    #[inline]
    pub(crate) fn active_lease_count(&self) -> usize {
        self.active_leases.load(Ordering::Acquire)
    }

    /// Acquires a shared Level 1 lease for one 256-byte inode slot.
    pub(crate) fn acquire_inode_read(
        self: &Arc<Self>,
        inode_id: u64,
        range: ByteRange,
        timeout: Duration,
    ) -> Result<InodeReadLease, DiskManagerError> {
        let shard = &self.leases[hash_u64_shard(inode_id)];
        let deadline = Instant::now() + timeout;
        let mut map = crate::lock_unpoisoned(&shard.map);
        loop {
            let entry = map.entry(inode_id).or_default();
            match entry.state.try_begin_read() {
                ReadBeginStep::Reused => {
                    self.active_leases.fetch_add(1, Ordering::AcqRel);
                    return Ok(InodeReadLease {
                        coord: self.clone(),
                        inode_id,
                        range,
                    });
                }
                ReadBeginStep::AcquireKernel => {
                    drop(map);
                    let file = self.file_arc();
                    let lock_res = lock_range_with_deadline(
                        &file,
                        libc::F_RDLCK as _,
                        range,
                        Some(deadline),
                        "acquire_inode_read",
                        None,
                    );
                    let mut map = crate::lock_unpoisoned(&shard.map);
                    let entry = map.entry(inode_id).or_default();
                    entry.state.finish_begin_read(lock_res.is_ok());
                    if lock_res.is_ok() {
                        entry.rd_file = Some(file);
                        shard.cv.notify_all();
                        self.active_leases.fetch_add(1, Ordering::AcqRel);
                        return Ok(InodeReadLease {
                            coord: self.clone(),
                            inode_id,
                            range,
                        });
                    }
                    if entry.state.is_idle() {
                        map.remove(&inode_id);
                    }
                    shard.cv.notify_all();
                    return Err(lock_res.unwrap_err());
                }
                ReadBeginStep::Wait => {
                    let now = Instant::now();
                    if now >= deadline {
                        return Err(DiskManagerError::LockTimeout {
                            op: "acquire_inode_read",
                        });
                    }
                    let rem = deadline.saturating_duration_since(now);
                    let (g, _) = shard
                        .cv
                        .wait_timeout(map, rem)
                        .unwrap_or_else(|e| e.into_inner());
                    map = g;
                }
            }
        }
    }

    fn release_inode_read(&self, inode_id: u64, range: ByteRange) {
        let shard = &self.leases[hash_u64_shard(inode_id)];
        let mut map = crate::lock_unpoisoned(&shard.map);
        loop {
            let Some(entry) = map.get_mut(&inode_id) else {
                return;
            };
            match entry.state.try_begin_read_release() {
                ReadReleaseStep::ReleasedLocal => return,
                ReadReleaseStep::ReleaseKernel => {
                    let file = entry.rd_file.take();
                    drop(map);
                    if let Some(f) = file {
                        unlock_range_raw(&f, range);
                    }
                    let mut map = crate::lock_unpoisoned(&shard.map);
                    if let Some(entry) = map.get_mut(&inode_id) {
                        entry.state.finish_read_release();
                        if entry.state.is_idle() {
                            map.remove(&inode_id);
                        }
                    }
                    shard.cv.notify_all();
                    return;
                }
                ReadReleaseStep::Wait => {
                    map = shard.cv.wait(map).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }

    /// Acquires an exclusive Level 1 lease for one 256-byte inode slot.
    pub(crate) fn acquire_inode_write(
        self: &Arc<Self>,
        inode_id: u64,
        range: ByteRange,
        behavior: OpenWriteBehavior,
        timeout: Duration,
    ) -> Result<InodeWriteLease, DiskManagerError> {
        let shard = &self.leases[hash_u64_shard(inode_id)];
        let deadline = match behavior {
            OpenWriteBehavior::FailFastBusy => None,
            OpenWriteBehavior::WaitTimeout => Some(Instant::now() + timeout),
        };
        let mut map = crate::lock_unpoisoned(&shard.map);
        loop {
            let entry = map.entry(inode_id).or_default();
            match entry.state.try_begin_write() {
                WriteBeginStep::AcquireKernel => {
                    drop(map);
                    let file = self.file_arc();
                    let lock_res = lock_range_with_deadline(
                        &file,
                        libc::F_WRLCK as _,
                        range,
                        deadline,
                        "acquire_inode_write",
                        Some(inode_id),
                    );
                    if let Err(err) = lock_res {
                        let mut map = crate::lock_unpoisoned(&shard.map);
                        if let Some(entry) = map.get_mut(&inode_id) {
                            entry.state.finish_write_release();
                            if entry.state.is_idle() {
                                map.remove(&inode_id);
                            }
                        }
                        shard.cv.notify_all();
                        return Err(err);
                    }
                    self.active_leases.fetch_add(1, Ordering::AcqRel);
                    return Ok(InodeWriteLease {
                        coord: self.clone(),
                        file,
                        inode_id,
                        range,
                    });
                }
                WriteBeginStep::Busy => {
                    let Some(dl) = deadline else {
                        return Err(DiskManagerError::AlreadyOpenForWrite { inode_id });
                    };
                    let now = Instant::now();
                    if now >= dl {
                        return Err(DiskManagerError::AlreadyOpenForWrite { inode_id });
                    }
                    let rem = dl.saturating_duration_since(now);
                    let (g, _) = shard
                        .cv
                        .wait_timeout(map, rem)
                        .unwrap_or_else(|e| e.into_inner());
                    map = g;
                }
            }
        }
    }

    fn release_inode_write(&self, file: &File, inode_id: u64, range: ByteRange) {
        // Unlock in the kernel BEFORE clearing `has_writer` and waking same-process waiters.
        unlock_range_raw(file, range);
        let shard = &self.leases[hash_u64_shard(inode_id)];
        let mut map = crate::lock_unpoisoned(&shard.map);
        if let Some(entry) = map.get_mut(&inode_id) {
            entry.state.finish_write_release();
            if entry.state.is_idle() {
                map.remove(&inode_id);
            }
        }
        shard.cv.notify_all();
    }

    /// Acquires the exclusive Level 2 allocator + WAL commit lock.
    pub(crate) fn acquire_alloc_wal<'a>(
        &'a self,
        range: ByteRange,
        timeout: Duration,
    ) -> Result<AllocWalLease<'a>, DiskManagerError> {
        let _guard = crate::lock_unpoisoned(&self.alloc_wal_mutex);
        let file = self.file_arc();
        lock_range_with_deadline(
            &file,
            libc::F_WRLCK as _,
            range,
            Some(Instant::now() + timeout),
            "acquire_alloc_wal",
            None,
        )?;
        self.active_leases.fetch_add(1, Ordering::AcqRel);
        Ok(AllocWalLease {
            coord: self,
            _guard,
            file,
            range,
        })
    }

    /// Acquires the exclusive full-metadata recovery lock `[0, data_block_start * 4096)`.
    pub(crate) fn acquire_recovery<'a>(
        &'a self,
        range: ByteRange,
        timeout: Duration,
    ) -> Result<RecoveryLease<'a>, DiskManagerError> {
        let _guard = crate::lock_unpoisoned(&self.recovery_mutex);
        let file = self.file_arc();
        lock_range_with_deadline(
            &file,
            libc::F_WRLCK as _,
            range,
            Some(Instant::now() + timeout),
            "acquire_recovery",
            None,
        )?;
        self.active_leases.fetch_add(1, Ordering::AcqRel);
        Ok(RecoveryLease {
            coord: self,
            _guard,
            file,
            range,
        })
    }
}

impl Drop for VolumeLockCoord {
    fn drop(&mut self) {
        let shard = &process_volume_registry()[hash_dev_ino_shard(self.key.0, self.key.1)];
        let mut guard = crate::lock_unpoisoned(shard);
        if let Some(weak) = guard.get(&self.key)
            && weak.strong_count() == 0
        {
            guard.remove(&self.key);
        }
    }
}

/// RAII guard for a shared Level 1 per-inode read lease.
pub(crate) struct InodeReadLease {
    coord: Arc<VolumeLockCoord>,
    inode_id: u64,
    range: ByteRange,
}

impl Drop for InodeReadLease {
    fn drop(&mut self) {
        self.coord.release_inode_read(self.inode_id, self.range);
        self.coord.active_leases.fetch_sub(1, Ordering::AcqRel);
    }
}

/// RAII guard for an exclusive Level 1 per-inode write lease.
pub(crate) struct InodeWriteLease {
    coord: Arc<VolumeLockCoord>,
    file: Arc<File>,
    inode_id: u64,
    range: ByteRange,
}

impl Drop for InodeWriteLease {
    fn drop(&mut self) {
        self.coord
            .release_inode_write(&self.file, self.inode_id, self.range);
        self.coord.active_leases.fetch_sub(1, Ordering::AcqRel);
    }
}

/// RAII guard for the exclusive Level 2 allocator + WAL commit lock.
pub(crate) struct AllocWalLease<'a> {
    coord: &'a VolumeLockCoord,
    _guard: std::sync::MutexGuard<'a, ()>,
    file: Arc<File>,
    range: ByteRange,
}

impl Drop for AllocWalLease<'_> {
    fn drop(&mut self) {
        unlock_range_raw(&self.file, self.range);
        self.coord.active_leases.fetch_sub(1, Ordering::AcqRel);
    }
}

/// RAII guard for the exclusive full-metadata recovery lock.
pub(crate) struct RecoveryLease<'a> {
    coord: &'a VolumeLockCoord,
    _guard: std::sync::MutexGuard<'a, ()>,
    file: Arc<File>,
    range: ByteRange,
}

impl Drop for RecoveryLease<'_> {
    fn drop(&mut self) {
        unlock_range_raw(&self.file, self.range);
        self.coord.active_leases.fetch_sub(1, Ordering::AcqRel);
    }
}

fn open_image_fd(path: &Path, writable: bool) -> Result<File, DiskManagerError> {
    let mut opts = OpenOptions::new();
    opts.read(true).write(writable);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.custom_flags(libc::O_NOFOLLOW);
    }
    opts.open(path).map_err(DiskManagerError::Io)
}

// =============================================================================
// Formal Verification Proofs (AWS Kani)
// =============================================================================

#[cfg(kani)]
mod kani_proofs {
    use super::*;

    fn symbolic_valid_v3_sb() -> SuperBlock {
        let block_count: u64 = kani::any();
        kani::assume(block_count >= 128 && block_count <= 1_048_576);
        let journaled: bool = kani::any();
        SuperBlock::new_v3(block_count, journaled)
    }

    #[kani::proof]
    fn proof_shared_lock_ranges_disjoint_and_no_overflow() {
        let sb = symbolic_valid_v3_sb();
        let id_a: u64 = kani::any();
        let id_b: u64 = kani::any();
        kani::assume(id_a < sb.usable_inode_count());
        kani::assume(id_b < sb.usable_inode_count());

        let wal = alloc_wal_lock_range(&sb).expect("valid v3 sb must have alloc/wal range");
        let rec = recovery_lock_range(&sb).expect("valid v3 sb must have recovery range");
        let ra = inode_slot_lock_range(&sb, id_a).expect("in-bounds inode range");
        let rb = inode_slot_lock_range(&sb, id_b).expect("in-bounds inode range");

        assert!(wal.len > 0 && wal.end().is_some());
        assert!(rec.len > 0 && rec.end().is_some());
        assert_eq!(ra.len, INODE_SLOT_SIZE as u64);
        assert_eq!(rb.len, INODE_SLOT_SIZE as u64);

        // Level 1 inode locks are strictly disjoint from Level 2 alloc/WAL lock.
        assert!(!ra.overlaps(wal));
        assert!(!rb.overlaps(wal));
        // Distinct inode slots never overlap.
        if id_a != id_b {
            assert!(!ra.overlaps(rb));
        }
        // Recovery lock strictly covers both Level 1 and Level 2.
        assert!(rec.start <= wal.start && wal.end().unwrap() <= rec.end().unwrap());
        assert!(rec.start <= ra.start && ra.end().unwrap() <= rec.end().unwrap());
        // Out-of-bounds inode IDs are rejected.
        assert!(inode_slot_lock_range(&sb, sb.usable_inode_count()).is_none());
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_shared_lock_inode_order_strictly_ascending() {
        let mut ids: [u64; 4] = [kani::any(), kani::any(), kani::any(), kani::any()];
        let len = sort_dedup_inode_ids(&mut ids);
        assert!(len >= 1 && len <= 4);
        for i in 1..len {
            assert!(ids[i - 1] < ids[i]);
        }
        kani::cover!(len == 4, "four distinct inodes ordered");
        kani::cover!(len < 4, "duplicate inodes collapsed");
    }

    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_shared_lease_refcount_state_machine() {
        let mut st = InodeLeaseState::default();
        let mut kernel_rd_held = false;
        let mut kernel_wr_held = false;

        for _ in 0..4 {
            let op: u8 = kani::any();
            match op % 4 {
                0 => match st.try_begin_read() {
                    ReadBeginStep::AcquireKernel => {
                        assert!(!kernel_rd_held && !kernel_wr_held);
                        let ok: bool = kani::any();
                        st.finish_begin_read(ok);
                        if ok {
                            kernel_rd_held = true;
                        }
                    }
                    ReadBeginStep::Reused => {
                        assert!(kernel_rd_held && !kernel_wr_held && st.readers >= 2);
                    }
                    ReadBeginStep::Wait => {}
                },
                1 => {
                    if st.readers > 0 && !st.kernel_busy {
                        match st.try_begin_read_release() {
                            ReadReleaseStep::ReleaseKernel => {
                                assert!(kernel_rd_held && !kernel_wr_held);
                                kernel_rd_held = false;
                                st.finish_read_release();
                            }
                            ReadReleaseStep::ReleasedLocal => {
                                assert!(kernel_rd_held && st.readers >= 1);
                            }
                            ReadReleaseStep::Wait => {}
                        }
                    }
                }
                2 => match st.try_begin_write() {
                    WriteBeginStep::AcquireKernel => {
                        assert!(!kernel_rd_held && !kernel_wr_held && st.readers == 0);
                        kernel_wr_held = true;
                    }
                    WriteBeginStep::Busy => {}
                },
                _ => {
                    if st.has_writer {
                        assert!(kernel_wr_held && !kernel_rd_held && st.readers == 0);
                        kernel_wr_held = false;
                        st.finish_write_release();
                    }
                }
            }
            // Fundamental mutual exclusion invariant: never both reader and writer locks.
            assert!(!(kernel_rd_held && kernel_wr_held));
            assert!(!(st.has_writer && st.readers > 0));
            assert_eq!(st.readers > 0, kernel_rd_held);
            assert_eq!(st.has_writer, kernel_wr_held);
        }
    }

    #[kani::proof]
    fn proof_shared_coherence_resolution_total() {
        let is_net: bool = kani::any();
        assert_eq!(
            resolve_coherence(SharedCoherenceMode::Auto, is_net),
            if is_net {
                EffectiveCoherence::NetworkStrict
            } else {
                EffectiveCoherence::LocalFast
            }
        );
        assert_eq!(
            resolve_coherence(SharedCoherenceMode::LocalFast, is_net),
            EffectiveCoherence::LocalFast
        );
        assert_eq!(
            resolve_coherence(SharedCoherenceMode::NetworkStrict, is_net),
            EffectiveCoherence::NetworkStrict
        );
    }
}
