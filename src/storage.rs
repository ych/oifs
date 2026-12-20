//! Pluggable image storage backing for [`crate::DiskManager`].
//!
//! OIFS supports two image storage backends over the exact same on-disk format:
//!
//! - [`StorageMode::Mmap`] (default): maps the entire `.img` container with `memmap2::MmapMut`
//!   for zero-copy memory access (`40–58 GB/s` on resident pages).
//! - [`StorageMode::FileIo`]: 100% `mmap`-free positional `pread(2)` / `pwrite(2)` I/O backed
//!   by in-memory write-through bitmaps, an in-memory WAL mirror (when journaled), and a
//!   bounded 16-shard 4 KiB metadata block cache. Eliminates `SIGBUS` crashes and `unsafe`
//!   memory-mapping hazards while keeping all I/O strictly in Safe Rust.

use crate::BLOCK_SIZE;
use crate::FxHashMap;
use crate::superblock::SuperBlock;
use memmap2::{Mmap, MmapMut, MmapOptions};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io;
use std::ops::{Deref, DerefMut};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock, RwLock};

/// Environment variable selecting the default storage mode (`mmap` or `pread`/`file`).
pub const STORAGE_MODE_ENV: &str = "OIFS_STORAGE_MODE";

/// Environment variable selecting the default [`StorageMode::FileIo`] user-space data page
/// cache budget in MiB (`0` disables caching; defaults to 32 MiB).
pub const FILE_IO_CACHE_MB_ENV: &str = "OIFS_FILE_IO_CACHE_MB";

/// Environment variable configuring the bitmap byte-size threshold above which
/// [`StorageMode::FileIo`] keeps bitmaps in on-demand 4 KiB paged mode instead of eagerly
/// pre-loading the full bitmap into RAM (in KiB; `0` forces lazy mode for all read-write images).
pub const FILE_IO_LAZY_BITMAP_KB_ENV: &str = "OIFS_FILE_IO_LAZY_BITMAP_KB";

/// Default user-space data page cache capacity for [`StorageMode::FileIo`] (32 MiB).
pub const DEFAULT_FILE_IO_CACHE_BYTES: usize = 32 * 1024 * 1024;

/// Maximum user-space data page cache capacity for [`StorageMode::FileIo`] (4 GiB).
pub const MAX_FILE_IO_CACHE_BYTES: usize = 4 * 1024 * 1024 * 1024;

/// Default bitmap size threshold (64 KiB = 16 bitmap blocks = 2 GiB data area) below which
/// read-write `FileIo` mounts preload bitmaps eagerly; read-only and larger images use lazy
/// on-demand 4 KiB paged bitmaps until a contiguous borrow or mutation is requested.
pub(crate) const DEFAULT_LAZY_BITMAP_THRESHOLD_BYTES: usize = 64 * 1024;

/// Returns `true` when [`FileBacking::configure_regions`] should pre-read an entire bitmap
/// eagerly at mount time rather than deferring to on-demand 4 KiB page reads.
#[inline]
pub(crate) const fn should_preload_bitmap_eagerly(
    read_only: bool,
    bitmap_len: usize,
    threshold_bytes: usize,
) -> bool {
    !read_only && bitmap_len <= threshold_bytes
}

fn default_lazy_bitmap_threshold_bytes() -> usize {
    if let Ok(val) = std::env::var(FILE_IO_LAZY_BITMAP_KB_ENV)
        && let Ok(kb) = val.trim().parse::<usize>()
    {
        return kb.saturating_mul(1024);
    }
    DEFAULT_LAZY_BITMAP_THRESHOLD_BYTES
}

/// Maximum read target size eligible for caching in [`DataPageCache`]. Larger streaming
/// reads bypass the cache to preserve sequential throughput and prevent scan pollution.
pub(crate) const MAX_CACHED_EXTENT: usize = 64 * 1024;

#[cfg(test)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum StorageTraceEvent {
    Flush,
    FlushRange { offset: usize, len: usize },
    JournalHeaderReset,
}

#[cfg(test)]
std::thread_local! {
    static STORAGE_TRACE: std::cell::RefCell<Option<Vec<StorageTraceEvent>>> =
        const { std::cell::RefCell::new(None) };
}

#[cfg(test)]
pub(crate) struct StorageTraceGuard;

#[cfg(test)]
impl Drop for StorageTraceGuard {
    fn drop(&mut self) {
        STORAGE_TRACE.with(|cell| {
            *cell.borrow_mut() = None;
        });
    }
}

#[cfg(test)]
pub(crate) fn start_storage_trace() -> StorageTraceGuard {
    STORAGE_TRACE.with(|cell| {
        *cell.borrow_mut() = Some(Vec::new());
    });
    StorageTraceGuard
}

#[cfg(test)]
pub(crate) fn take_storage_trace() -> Vec<StorageTraceEvent> {
    STORAGE_TRACE.with(|cell| cell.borrow_mut().take().unwrap_or_default())
}

#[cfg(test)]
#[inline]
fn record_storage_trace(ev: StorageTraceEvent) {
    STORAGE_TRACE.with(|cell| {
        if let Some(ref mut log) = *cell.borrow_mut() {
            log.push(ev);
        }
    });
}

/// Process-wide override for the default storage mode (0 = unset, 1 = Mmap, 2 = FileIo).
static DEFAULT_STORAGE_MODE_OVERRIDE: std::sync::atomic::AtomicU8 =
    std::sync::atomic::AtomicU8::new(0);

/// Sets a process-wide default [`StorageMode`] used by `DiskManager::open*` constructors
/// that do not specify an explicit mode (takes precedence over [`STORAGE_MODE_ENV`]).
pub fn set_default_storage_mode(mode: StorageMode) {
    let encoded = match mode {
        StorageMode::Mmap => 1,
        StorageMode::FileIo => 2,
    };
    DEFAULT_STORAGE_MODE_OVERRIDE.store(encoded, std::sync::atomic::Ordering::Relaxed);
}

/// Resolves the effective default [`StorageMode`] from the process override,
/// [`STORAGE_MODE_ENV`], or [`StorageMode::Mmap`].
#[inline]
pub fn default_storage_mode() -> StorageMode {
    match DEFAULT_STORAGE_MODE_OVERRIDE.load(std::sync::atomic::Ordering::Relaxed) {
        1 => StorageMode::Mmap,
        2 => StorageMode::FileIo,
        _ => StorageMode::from_env().unwrap_or(StorageMode::Mmap),
    }
}

/// Image storage backend mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize, Default)]
#[repr(u8)]
pub enum StorageMode {
    /// Memory-mapped container (`memmap2::MmapMut`, default).
    #[default]
    Mmap = 0,
    /// Pure positional `pread`/`pwrite` I/O without calling `mmap()`.
    FileIo = 1,
}

impl StorageMode {
    /// Parses a storage mode name (`mmap`, `pread`, `file`, `file_io`, `no-mmap`).
    pub fn parse(name: &str) -> Option<Self> {
        match name.trim().to_ascii_lowercase().as_str() {
            "mmap" => Some(Self::Mmap),
            "pread" | "pwrite" | "file" | "file_io" | "fileio" | "no-mmap" | "nommap" => {
                Some(Self::FileIo)
            }
            _ => None,
        }
    }

    /// Reads [`STORAGE_MODE_ENV`]. Unset or unrecognized values return `None`.
    pub fn from_env() -> Option<Self> {
        std::env::var(STORAGE_MODE_ENV)
            .ok()
            .and_then(|v| Self::parse(&v))
    }
}

#[doc(hidden)]
pub mod crash_sim {
    use std::cell::RefCell;
    use std::fs::File;
    use std::io;
    use std::path::Path;
    use std::sync::atomic::{AtomicUsize, Ordering};

    static FILE_IO_TRACE_ACTIVE: AtomicUsize = AtomicUsize::new(0);

    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum FileIoTraceEvent {
        Write { offset: u64, data: Vec<u8> },
        Sync,
        SetLen { new_len: u64 },
    }

    struct FileIoTraceState {
        target_id: Option<(u64, u64)>,
        events: Vec<FileIoTraceEvent>,
    }

    std::thread_local! {
        static FILE_IO_TRACE: RefCell<Option<FileIoTraceState>> = const { RefCell::new(None) };
    }

    pub struct FileIoTraceGuard;

    impl Drop for FileIoTraceGuard {
        fn drop(&mut self) {
            let had_state = FILE_IO_TRACE.with(|cell| cell.borrow_mut().take().is_some());
            if had_state {
                FILE_IO_TRACE_ACTIVE.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    #[cfg(unix)]
    fn file_identity_from_meta(meta: &std::fs::Metadata) -> Option<(u64, u64)> {
        use std::os::unix::fs::MetadataExt;
        Some((meta.dev(), meta.ino()))
    }

    #[cfg(not(unix))]
    fn file_identity_from_meta(_meta: &std::fs::Metadata) -> Option<(u64, u64)> {
        None
    }

    pub fn start_file_io_trace(path: &Path) -> io::Result<FileIoTraceGuard> {
        let target_id = if path.exists() {
            file_identity_from_meta(&std::fs::metadata(path)?)
        } else {
            None
        };
        let prev = FILE_IO_TRACE.with(|cell| {
            cell.borrow_mut().replace(FileIoTraceState {
                target_id,
                events: Vec::new(),
            })
        });
        if prev.is_none() {
            FILE_IO_TRACE_ACTIVE.fetch_add(1, Ordering::AcqRel);
        }
        Ok(FileIoTraceGuard)
    }

    pub fn take_file_io_trace() -> Vec<FileIoTraceEvent> {
        FILE_IO_TRACE.with(|cell| {
            cell.borrow_mut()
                .as_mut()
                .map(|st| std::mem::take(&mut st.events))
                .unwrap_or_default()
        })
    }

    fn push_for_file(file: &File, event: FileIoTraceEvent) {
        FILE_IO_TRACE.with(|cell| {
            let mut guard = cell.borrow_mut();
            let Some(st) = guard.as_mut() else {
                return;
            };
            if let Some(expected_id) = st.target_id {
                let Ok(meta) = file.metadata() else {
                    return;
                };
                if file_identity_from_meta(&meta) != Some(expected_id) {
                    return;
                }
            }
            st.events.push(event);
        });
    }

    #[inline]
    pub(crate) fn record_write(file: &File, offset: u64, data: &[u8]) {
        if FILE_IO_TRACE_ACTIVE.load(Ordering::Relaxed) == 0 {
            return;
        }
        push_for_file(
            file,
            FileIoTraceEvent::Write {
                offset,
                data: data.to_vec(),
            },
        );
    }

    #[inline]
    pub(crate) fn record_sync(file: &File) {
        if FILE_IO_TRACE_ACTIVE.load(Ordering::Relaxed) == 0 {
            return;
        }
        push_for_file(file, FileIoTraceEvent::Sync);
    }

    #[inline]
    pub(crate) fn record_set_len(file: &File, new_len: u64) {
        if FILE_IO_TRACE_ACTIVE.load(Ordering::Relaxed) == 0 {
            return;
        }
        push_for_file(file, FileIoTraceEvent::SetLen { new_len });
    }

    static FAULT_INJECT_ACTIVE: AtomicUsize = AtomicUsize::new(0);

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FaultOp {
        Read { offset: u64, len: usize },
        Write { offset: u64, len: usize },
        Sync,
        SetLen { new_len: u64 },
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FaultTarget {
        AnyWriteOrSync,
        WriteOnly,
        SyncOnly,
        ReadOnly,
        SetLenOnly,
        AnyOp,
    }

    impl FaultTarget {
        #[inline]
        pub const fn matches(self, op: FaultOp) -> bool {
            match self {
                Self::AnyWriteOrSync => matches!(
                    op,
                    FaultOp::Write { .. } | FaultOp::Sync | FaultOp::SetLen { .. }
                ),
                Self::WriteOnly => matches!(op, FaultOp::Write { .. }),
                Self::SyncOnly => matches!(op, FaultOp::Sync),
                Self::ReadOnly => matches!(op, FaultOp::Read { .. }),
                Self::SetLenOnly => matches!(op, FaultOp::SetLen { .. }),
                Self::AnyOp => true,
            }
        }
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FaultErrorKind {
        IoError,
        NoSpace,
        TornWrite { keep_bytes: usize },
    }

    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum FaultSchedule {
        FailNth(usize),
        FailFrom(usize),
    }

    #[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
    pub struct FaultStats {
        pub ops_seen: usize,
        pub faults_injected: usize,
    }

    pub(crate) struct FaultRuleState {
        target: FaultTarget,
        schedule: FaultSchedule,
        kind: FaultErrorKind,
        stats: FaultStats,
    }

    impl FaultRuleState {
        #[inline]
        pub(crate) const fn new(
            target: FaultTarget,
            schedule: FaultSchedule,
            kind: FaultErrorKind,
        ) -> Self {
            Self {
                target,
                schedule,
                kind,
                stats: FaultStats {
                    ops_seen: 0,
                    faults_injected: 0,
                },
            }
        }

        #[inline]
        pub(crate) fn step(&mut self, op: FaultOp) -> Option<FaultErrorKind> {
            if !self.target.matches(op) {
                return None;
            }
            self.stats.ops_seen = self.stats.ops_seen.saturating_add(1);
            let triggered = match self.schedule {
                FaultSchedule::FailNth(n) => n > 0 && self.stats.ops_seen == n,
                FaultSchedule::FailFrom(start_n) => start_n > 0 && self.stats.ops_seen >= start_n,
            };
            if triggered {
                self.stats.faults_injected = self.stats.faults_injected.saturating_add(1);
                Some(self.kind)
            } else {
                None
            }
        }

        #[inline]
        pub(crate) const fn stats(&self) -> FaultStats {
            self.stats
        }
    }

    struct FaultInjectorState {
        target_id: Option<(u64, u64)>,
        rule: FaultRuleState,
        last_stats: FaultStats,
    }

    std::thread_local! {
        static FAULT_INJECTOR: RefCell<Option<FaultInjectorState>> = const { RefCell::new(None) };
        static LAST_FAULT_STATS: RefCell<FaultStats> = const { RefCell::new(FaultStats { ops_seen: 0, faults_injected: 0 }) };
    }

    /// RAII guard activating deterministic per-thread I/O fault injection until dropped.
    pub struct FaultInjectorGuard;

    impl Drop for FaultInjectorGuard {
        fn drop(&mut self) {
            let dropped = FAULT_INJECTOR.with(|cell| cell.borrow_mut().take());
            if let Some(st) = dropped {
                LAST_FAULT_STATS.with(|s| *s.borrow_mut() = st.rule.stats());
                FAULT_INJECT_ACTIVE.fetch_sub(1, Ordering::AcqRel);
            }
        }
    }

    fn install_fault_injector(
        path: &Path,
        target: FaultTarget,
        schedule: FaultSchedule,
        kind: FaultErrorKind,
    ) -> io::Result<FaultInjectorGuard> {
        let target_id = if path.exists() {
            file_identity_from_meta(&std::fs::metadata(path)?)
        } else {
            None
        };
        let rule = FaultRuleState::new(target, schedule, kind);
        let initial_stats = rule.stats();
        let prev = FAULT_INJECTOR.with(|cell| {
            cell.borrow_mut().replace(FaultInjectorState {
                target_id,
                rule,
                last_stats: initial_stats,
            })
        });
        if prev.is_none() {
            FAULT_INJECT_ACTIVE.fetch_add(1, Ordering::AcqRel);
        }
        LAST_FAULT_STATS.with(|s| *s.borrow_mut() = initial_stats);
        Ok(FaultInjectorGuard)
    }

    /// Injects a single deterministic fault on the 1-indexed `n`-th matching `FileIo` op.
    pub fn fail_nth(
        path: &Path,
        target: FaultTarget,
        n: usize,
        kind: FaultErrorKind,
    ) -> io::Result<FaultInjectorGuard> {
        install_fault_injector(path, target, FaultSchedule::FailNth(n), kind)
    }

    /// Injects faults starting at the 1-indexed `start_n`-th matching `FileIo` op and every
    /// subsequent matching op until the returned guard is dropped.
    pub fn fail_from(
        path: &Path,
        target: FaultTarget,
        start_n: usize,
        kind: FaultErrorKind,
    ) -> io::Result<FaultInjectorGuard> {
        install_fault_injector(path, target, FaultSchedule::FailFrom(start_n), kind)
    }

    /// Returns statistics for the currently active (or most recently dropped) fault injector.
    pub fn fault_stats() -> FaultStats {
        FAULT_INJECTOR.with(|cell| {
            if let Some(ref st) = *cell.borrow() {
                st.rule.stats()
            } else {
                LAST_FAULT_STATS.with(|s| *s.borrow())
            }
        })
    }

    #[inline]
    pub(crate) fn make_fault_io_error(kind: FaultErrorKind) -> io::Error {
        match kind {
            FaultErrorKind::IoError => io::Error::other("crash_sim: injected I/O error"),
            FaultErrorKind::NoSpace => {
                #[cfg(unix)]
                {
                    io::Error::from_raw_os_error(libc::ENOSPC)
                }
                #[cfg(not(unix))]
                {
                    io::Error::new(io::ErrorKind::StorageFull, "crash_sim: injected ENOSPC")
                }
            }
            FaultErrorKind::TornWrite { .. } => io::Error::other("crash_sim: injected torn write"),
        }
    }

    fn eval_fault_for_file(file: &File, op: FaultOp) -> Option<FaultErrorKind> {
        FAULT_INJECTOR.with(|cell| {
            let mut guard = cell.borrow_mut();
            let st = guard.as_mut()?;
            if let Some(expected_id) = st.target_id {
                let Ok(meta) = file.metadata() else {
                    return None;
                };
                if file_identity_from_meta(&meta) != Some(expected_id) {
                    return None;
                }
            }
            let res = st.rule.step(op);
            st.last_stats = st.rule.stats();
            LAST_FAULT_STATS.with(|s| *s.borrow_mut() = st.last_stats);
            res
        })
    }

    #[inline]
    pub(crate) fn check_write_fault(
        file: &File,
        offset: u64,
        len: usize,
    ) -> Option<FaultErrorKind> {
        if FAULT_INJECT_ACTIVE.load(Ordering::Relaxed) == 0 {
            return None;
        }
        eval_fault_for_file(file, FaultOp::Write { offset, len })
    }

    #[inline]
    pub(crate) fn check_read_fault(file: &File, offset: u64, len: usize) -> io::Result<()> {
        if FAULT_INJECT_ACTIVE.load(Ordering::Relaxed) == 0 {
            return Ok(());
        }
        if let Some(kind) = eval_fault_for_file(file, FaultOp::Read { offset, len }) {
            return Err(make_fault_io_error(kind));
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn check_sync_fault(file: &File) -> io::Result<()> {
        if FAULT_INJECT_ACTIVE.load(Ordering::Relaxed) == 0 {
            return Ok(());
        }
        if let Some(kind) = eval_fault_for_file(file, FaultOp::Sync) {
            return Err(make_fault_io_error(kind));
        }
        Ok(())
    }

    #[inline]
    pub(crate) fn check_set_len_fault(file: &File, new_len: u64) -> io::Result<()> {
        if FAULT_INJECT_ACTIVE.load(Ordering::Relaxed) == 0 {
            return Ok(());
        }
        if let Some(kind) = eval_fault_for_file(file, FaultOp::SetLen { new_len }) {
            return Err(make_fault_io_error(kind));
        }
        Ok(())
    }

    /// Deterministic `SplitMix64` PRNG for reproducible DST fault & workload simulation.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub struct DetRng(u64);

    impl DetRng {
        #[inline]
        pub const fn new(seed: u64) -> Self {
            Self(seed)
        }

        #[inline]
        pub fn next_u64(&mut self) -> u64 {
            self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
            let mut z = self.0;
            z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
            z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
            z ^ (z >> 31)
        }

        #[inline]
        pub fn gen_range(&mut self, upper: usize) -> usize {
            if upper <= 1 {
                return 0;
            }
            (self.next_u64() % (upper as u64)) as usize
        }

        #[inline]
        pub fn gen_bool(&mut self, num: u64, den: u64) -> bool {
            if den == 0 {
                return false;
            }
            (self.next_u64() % den) < num
        }
    }
}

/// Static zero block used to zero freshly allocated blocks via `pwrite` without heap allocation.
static ZERO_BLOCK: [u8; BLOCK_SIZE] = [0u8; BLOCK_SIZE];

#[cfg(unix)]
#[inline]
pub(crate) fn file_read_exact_at(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    crash_sim::check_read_fault(file, offset, buf.len())?;
    file.read_exact_at(buf, offset)
}

/// Direct positional read bypassing `FileIo` caches and `crash_sim` read faults (used for live
/// Block 0 fencing verification without disturbing fault-injection read schedules).
#[cfg(unix)]
#[inline]
pub(crate) fn read_exact_at_direct(file: &File, offset: u64, buf: &mut [u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    let mut cur_off = offset;
    let mut rem = buf;
    while !rem.is_empty() {
        match file.read_at(rem, cur_off) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF during direct positional read",
                ));
            }
            Ok(n) => {
                cur_off += n as u64;
                rem = &mut rem[n..];
            }
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        }
    }
    Ok(())
}

#[cfg(unix)]
fn file_read_exact_blocks_at(
    file: &File,
    offset: u64,
    pages: &mut [Arc<[u8; BLOCK_SIZE]>],
) -> io::Result<()> {
    use std::os::unix::io::AsRawFd;
    const MAX_IOV: usize = 32;
    let total_bytes = pages.len().saturating_mul(BLOCK_SIZE);
    crash_sim::check_read_fault(file, offset, total_bytes)?;
    let fd = file.as_raw_fd();
    let total_pages = pages.len();
    let mut page_base = 0usize;
    while page_base < total_pages {
        let chunk_end = (page_base + MAX_IOV).min(total_pages);
        let chunk_pages = &mut pages[page_base..chunk_end];
        let chunk_off = offset
            .checked_add((page_base * BLOCK_SIZE) as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "read offset overflow"))?;
        let chunk_total = chunk_pages.len() * BLOCK_SIZE;
        let mut chunk_pos = 0usize;
        while chunk_pos < chunk_total {
            let first_page = chunk_pos / BLOCK_SIZE;
            let first_in_page = chunk_pos % BLOCK_SIZE;
            let mut iovs = [libc::iovec {
                iov_base: std::ptr::null_mut(),
                iov_len: 0,
            }; MAX_IOV];
            let mut iov_cnt = 0usize;
            for (p_idx, page) in chunk_pages.iter_mut().enumerate().skip(first_page) {
                let start_in_p = if p_idx == first_page {
                    first_in_page
                } else {
                    0
                };
                let buf = Arc::get_mut(page).expect("newly allocated page Arc is unique");
                iovs[iov_cnt] = libc::iovec {
                    iov_base: buf[start_in_p..].as_mut_ptr().cast::<libc::c_void>(),
                    iov_len: BLOCK_SIZE - start_in_p,
                };
                iov_cnt += 1;
            }
            let sys_off = libc::off_t::try_from(chunk_off + chunk_pos as u64).map_err(|_| {
                io::Error::new(io::ErrorKind::InvalidInput, "read offset overflow")
            })?;
            // SAFETY: `fd` is open for the duration of `file`, and every `iovec` points to a
            // valid, disjoint mutable page buffer owned by `chunk_pages` for `iov_cnt` entries.
            let n = unsafe { libc::preadv(fd, iovs.as_ptr(), iov_cnt as libc::c_int, sys_off) };
            if n < 0 {
                let err = io::Error::last_os_error();
                if err.kind() == io::ErrorKind::Interrupted {
                    continue;
                }
                return Err(err);
            }
            if n == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF during positional vector read",
                ));
            }
            chunk_pos += n as usize;
        }
        page_base += chunk_pages.len();
    }
    Ok(())
}

#[cfg(not(unix))]
fn file_read_exact_blocks_at(
    file: &File,
    offset: u64,
    pages: &mut [Arc<[u8; BLOCK_SIZE]>],
) -> io::Result<()> {
    for (i, page) in pages.iter_mut().enumerate() {
        let buf = Arc::get_mut(page).expect("newly allocated page Arc is unique");
        file_read_exact_at(file, offset + (i * BLOCK_SIZE) as u64, &mut buf[..])?;
    }
    Ok(())
}

/// Allocates a zero-initialized `BLOCK_SIZE` page wrapped in an [`Arc`] directly on the heap
/// without staging a 4 KiB array on the stack.
#[inline]
pub(crate) fn alloc_zeroed_arc_block() -> Arc<[u8; BLOCK_SIZE]> {
    // SAFETY: `[u8; BLOCK_SIZE]` is an array of plain bytes for which all-zeros is a valid
    // initialized bit pattern, and `Arc::new_zeroed()` zeroes all `BLOCK_SIZE` bytes before
    // `assume_init()`.
    unsafe { Arc::<[u8; BLOCK_SIZE]>::new_zeroed().assume_init() }
}

#[cfg(unix)]
#[inline]
pub(crate) fn file_write_all_at(file: &File, offset: u64, buf: &[u8]) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    if let Some(kind) = crash_sim::check_write_fault(file, offset, buf.len()) {
        if let crash_sim::FaultErrorKind::TornWrite { keep_bytes } = kind {
            let keep = keep_bytes.min(buf.len());
            if keep > 0 {
                file.write_all_at(&buf[..keep], offset)?;
                crash_sim::record_write(file, offset, &buf[..keep]);
            }
        }
        return Err(crash_sim::make_fault_io_error(kind));
    }
    file.write_all_at(buf, offset)?;
    crash_sim::record_write(file, offset, buf);
    Ok(())
}

#[cfg(windows)]
pub(crate) fn file_read_exact_at(
    file: &File,
    mut offset: u64,
    mut buf: &mut [u8],
) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    crash_sim::check_read_fault(file, offset, buf.len())?;
    while !buf.is_empty() {
        let n = file.seek_read(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "unexpected EOF during positional read",
            ));
        }
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

/// Direct positional read bypassing `FileIo` caches and `crash_sim` read faults.
#[cfg(windows)]
pub(crate) fn read_exact_at_direct(
    file: &File,
    mut offset: u64,
    mut buf: &mut [u8],
) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    while !buf.is_empty() {
        let n = match file.seek_read(buf, offset) {
            Ok(0) => {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "unexpected EOF during direct positional read",
                ));
            }
            Ok(n) => n,
            Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
            Err(e) => return Err(e),
        };
        offset += n as u64;
        buf = &mut buf[n..];
    }
    Ok(())
}

#[cfg(windows)]
pub(crate) fn file_write_all_at(file: &File, mut offset: u64, mut buf: &[u8]) -> io::Result<()> {
    use std::os::windows::fs::FileExt;
    if let Some(kind) = crash_sim::check_write_fault(file, offset, buf.len()) {
        if let crash_sim::FaultErrorKind::TornWrite { keep_bytes } = kind {
            let keep = keep_bytes.min(buf.len());
            if keep > 0 {
                let orig_offset = offset;
                let mut part = &buf[..keep];
                let orig_part = part;
                while !part.is_empty() {
                    let n = file.seek_write(part, offset)?;
                    if n == 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::WriteZero,
                            "failed to write torn-write prefix",
                        ));
                    }
                    offset += n as u64;
                    part = &part[n..];
                }
                crash_sim::record_write(file, orig_offset, orig_part);
            }
        }
        return Err(crash_sim::make_fault_io_error(kind));
    }
    let orig_offset = offset;
    let orig_buf = buf;
    while !buf.is_empty() {
        let n = file.seek_write(buf, offset)?;
        if n == 0 {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "failed to write whole buffer during positional write",
            ));
        }
        offset += n as u64;
        buf = &buf[n..];
    }
    crash_sim::record_write(file, orig_offset, orig_buf);
    Ok(())
}

struct ShardedCacheEntry {
    data: Arc<[u8; BLOCK_SIZE]>,
    referenced: AtomicBool,
}

struct ShardedCacheShard {
    map: FxHashMap<u64, ShardedCacheEntry>,
    ring: Vec<u64>,
    hand: usize,
}

impl ShardedCacheShard {
    fn new() -> Self {
        Self {
            map: FxHashMap::default(),
            ring: Vec::new(),
            hand: 0,
        }
    }
}

/// Sharded bounded Second-Chance Clock 4 KiB block cache for [`FileBacking`].
///
/// Entries are stored behind `Arc<[u8; BLOCK_SIZE]>` so `get()` releases its shard read lock
/// before returning — making nested `with_block` calls strictly deadlock-free even when two
/// blocks hash to the same shard.
struct ShardedBlockCache<const NUM_SHARDS: usize, const INITIAL_REF: bool> {
    shards: Box<[crate::CachePadded<RwLock<ShardedCacheShard>>]>,
    counters: Box<[crate::CachePadded<crate::metrics::CacheShardCounters>]>,
    /// Maximum cached blocks per shard (`0` disables the cache).
    max_per_shard: crate::CachePadded<AtomicUsize>,
    /// Total currently cached blocks across all shards; allows `O(1)` lock-free skip on writes
    /// when the cache is empty.
    count: crate::CachePadded<AtomicUsize>,
}

type MetadataBlockCache = ShardedBlockCache<16, false>;
type DataPageCache = ShardedBlockCache<64, true>;

impl<const NUM_SHARDS: usize, const INITIAL_REF: bool>
    ShardedBlockCache<NUM_SHARDS, INITIAL_REF>
{
    const NUM_SHARDS: usize = NUM_SHARDS;

    fn with_max_per_shard(max_per_shard: usize) -> Self {
        let mut shards = Vec::with_capacity(NUM_SHARDS);
        for _ in 0..NUM_SHARDS {
            shards.push(crate::CachePadded::new(RwLock::new(
                ShardedCacheShard::new(),
            )));
        }
        Self {
            shards: shards.into_boxed_slice(),
            counters: crate::metrics::CacheShardCounters::new_boxed(NUM_SHARDS),
            max_per_shard: crate::CachePadded::new(AtomicUsize::new(max_per_shard)),
            count: crate::CachePadded::new(AtomicUsize::new(0)),
        }
    }

    #[inline]
    fn shard_idx(block_id: u64) -> usize {
        // Fibonacci hash mix for uniform shard distribution (requires NUM_SHARDS power of 2)
        let shift = 64 - NUM_SHARDS.trailing_zeros();
        ((block_id.wrapping_mul(0x9E37_79B9_7F4A_7C15)) >> shift) as usize
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.count.load(Ordering::Acquire) == 0
    }

    #[inline]
    fn is_enabled(&self) -> bool {
        self.max_per_shard.load(Ordering::Relaxed) > 0
    }

    #[inline]
    fn read_shard(&self, block_id: u64) -> std::sync::RwLockReadGuard<'_, ShardedCacheShard> {
        self.shards[Self::shard_idx(block_id)]
            .read()
            .unwrap_or_else(|e| e.into_inner())
    }

    #[inline]
    fn get_hit_entry(shard: &ShardedCacheShard, block_id: u64) -> Option<&ShardedCacheEntry> {
        let entry = shard.map.get(&block_id)?;
        if !entry.referenced.load(Ordering::Relaxed) {
            entry.referenced.store(true, Ordering::Relaxed);
        }
        Some(entry)
    }

    #[inline]
    fn get(&self, block_id: u64) -> Option<Arc<[u8; BLOCK_SIZE]>> {
        let idx = Self::shard_idx(block_id);
        if self.count.load(Ordering::Relaxed) == 0 {
            self.counters[idx].record_miss();
            return None;
        }
        let shard = self.shards[idx].read().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = Self::get_hit_entry(&shard, block_id) {
            self.counters[idx].record_hit();
            Some(Arc::clone(&entry.data))
        } else {
            self.counters[idx].record_miss();
            None
        }
    }

    /// Reads an 8-byte little-endian `u64` directly under the leaf shard read lock without
    /// cloning the `Arc`, eliminating atomic refcount contention on hot indirect pointer blocks.
    #[cfg_attr(not(test), allow(dead_code))]
    #[inline]
    fn read_u64_le(&self, block_id: u64, off: usize) -> Option<u64> {
        self.read_u64_le_checked(block_id, off, false)
            .and_then(Result::ok)
    }

    /// Lockless cached `u64` slot read that optionally verifies the block's `OIND` CRC32C trailer
    /// while still holding only the leaf shard read lock.
    #[inline]
    fn read_u64_le_checked(
        &self,
        block_id: u64,
        off: usize,
        verify_crc: bool,
    ) -> Option<Result<u64, ()>> {
        if self.count.load(Ordering::Relaxed) == 0 {
            return None;
        }
        let idx = Self::shard_idx(block_id);
        let shard = self.shards[idx].read().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = Self::get_hit_entry(&shard, block_id) {
            if verify_crc && !crate::inode::verify_indirect_block(&entry.data[..]) {
                return Some(Err(()));
            }
            self.counters[idx].record_hit();
            Some(Ok(u64::from_le_bytes(
                entry.data[off..off + 8].try_into().unwrap(),
            )))
        } else {
            None
        }
    }

    /// Returns `true` if `block_id` is currently cached (shared shard read lock only).
    #[inline]
    fn contains(&self, block_id: u64) -> bool {
        if self.count.load(Ordering::Relaxed) == 0 {
            return false;
        }
        self.read_shard(block_id).map.contains_key(&block_id)
    }

    /// Attempts to copy `[in_blk_off..in_blk_off + dst.len()]` from a cached block.
    /// Returns `true` on hit (under a shared shard read lock with lock-free clock bit update).
    #[inline]
    fn try_copy_into(&self, block_id: u64, in_blk_off: usize, dst: &mut [u8]) -> bool {
        let idx = Self::shard_idx(block_id);
        if self.count.load(Ordering::Relaxed) == 0 {
            self.counters[idx].record_miss();
            return false;
        }
        let shard = self.shards[idx].read().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = Self::get_hit_entry(&shard, block_id) {
            self.counters[idx].record_hit();
            dst.copy_from_slice(&entry.data[in_blk_off..in_blk_off + dst.len()]);
            true
        } else {
            self.counters[idx].record_miss();
            false
        }
    }

    /// Returns an `Arc`-pinned handle to a cached 4 KiB block on hit (under a shared shard read
    /// lock with lock-free clock bit update).
    #[inline]
    fn get_arc(&self, block_id: u64) -> Option<Arc<[u8; BLOCK_SIZE]>> {
        self.get(block_id)
    }

    #[inline]
    fn compact_ring_locked(shard: &mut ShardedCacheShard, limit: usize) {
        if shard.map.is_empty() {
            shard.ring.clear();
            shard.hand = 0;
        } else if shard.ring.len() > shard.map.len().saturating_mul(2).max(16) {
            shard.ring.clear();
            shard.ring.extend(shard.map.keys().copied());
            shard.hand = 0;
        }
        let max_cap = limit.saturating_mul(4).max(64);
        if shard.ring.capacity() > max_cap {
            shard.ring.shrink_to(limit.saturating_mul(2).max(32));
        }
    }

    fn evict_one_locked(shard: &mut ShardedCacheShard, limit: usize) -> Option<u64> {
        if shard.map.is_empty() {
            shard.ring.clear();
            shard.hand = 0;
            return None;
        }
        // Compact and deduplicate ring if stale/duplicate keys accumulated after invalidations.
        if shard.ring.len() > shard.map.len().saturating_mul(2).max(16) {
            Self::compact_ring_locked(shard, limit);
        }
        let max_steps = shard.ring.len().saturating_mul(2).saturating_add(1);
        for _ in 0..max_steps {
            if shard.ring.is_empty() {
                break;
            }
            if shard.hand >= shard.ring.len() {
                shard.hand = 0;
            }
            let key = shard.ring[shard.hand];
            let evict_now = match shard.map.get(&key) {
                Some(entry) => !entry.referenced.swap(false, Ordering::Relaxed),
                None => {
                    shard.ring.swap_remove(shard.hand);
                    continue;
                }
            };
            if evict_now {
                shard.ring.swap_remove(shard.hand);
                shard.map.remove(&key);
                return Some(key);
            }
            shard.hand += 1;
        }
        if let Some(&key) = shard.map.keys().next() {
            shard.map.remove(&key);
            return Some(key);
        }
        None
    }

    #[inline]
    fn insert(&self, block_id: u64, block: Arc<[u8; BLOCK_SIZE]>) {
        if self.max_per_shard.load(Ordering::Acquire) == 0 {
            return;
        }
        let idx = Self::shard_idx(block_id);
        let mut shard = self.shards[idx]
            .write()
            .unwrap_or_else(|e| e.into_inner());
        let limit = self.max_per_shard.load(Ordering::Acquire);
        if limit == 0 {
            return;
        }
        if let Some(existing) = shard.map.get_mut(&block_id) {
            existing.data = block;
            existing.referenced.store(true, Ordering::Relaxed);
            return;
        }
        let mut net_delta: isize = 1;
        while shard.map.len() >= limit {
            if Self::evict_one_locked(&mut shard, limit).is_some() {
                self.counters[idx].record_eviction();
                net_delta -= 1;
            } else {
                break;
            }
        }
        shard.map.insert(
            block_id,
            ShardedCacheEntry {
                data: block,
                referenced: AtomicBool::new(INITIAL_REF),
            },
        );
        if shard.ring.len() > shard.map.len().saturating_mul(2).max(16) {
            Self::compact_ring_locked(&mut shard, limit);
        }
        shard.ring.push(block_id);
        if net_delta > 0 {
            self.count.fetch_add(net_delta as usize, Ordering::AcqRel);
        } else if net_delta < 0 {
            self.count
                .fetch_sub((-net_delta) as usize, Ordering::AcqRel);
        }
    }

    #[inline]
    fn update_if_present(&self, block_id: u64, offset_in_block: usize, data: &[u8]) {
        if self.count.load(Ordering::Acquire) == 0 {
            return;
        }
        let idx = Self::shard_idx(block_id);
        {
            let shard = self.shards[idx].read().unwrap_or_else(|e| e.into_inner());
            if !shard.map.contains_key(&block_id) {
                return;
            }
        }
        let mut shard = self.shards[idx].write().unwrap_or_else(|e| e.into_inner());
        if let Some(entry) = shard.map.get_mut(&block_id) {
            let end = (offset_in_block + data.len()).min(BLOCK_SIZE);
            if offset_in_block < end {
                // `Arc::make_mut` mutates in place when uniquely owned, or clones into a new page
                // (COW isolation) if a reader holds a pinned `Arc<[u8; BLOCK_SIZE]>`.
                let blk = Arc::make_mut(&mut entry.data);
                blk[offset_in_block..end].copy_from_slice(&data[..end - offset_in_block]);
            }
        }
    }

    #[inline]
    fn invalidate(&self, block_id: u64) {
        if self.count.load(Ordering::Acquire) == 0 {
            return;
        }
        let idx = Self::shard_idx(block_id);
        {
            let shard = self.shards[idx].read().unwrap_or_else(|e| e.into_inner());
            if !shard.map.contains_key(&block_id) {
                return;
            }
        }
        let mut shard = self.shards[idx].write().unwrap_or_else(|e| e.into_inner());
        if shard.map.remove(&block_id).is_some() {
            self.count.fetch_sub(1, Ordering::AcqRel);
            let limit = self.max_per_shard.load(Ordering::Acquire);
            if shard.map.is_empty() || shard.ring.len() > shard.map.len().saturating_mul(2).max(16)
            {
                Self::compact_ring_locked(&mut shard, limit);
            }
        }
    }

    fn invalidate_block_range(&self, first_blk: u64, last_blk: u64) {
        if self.count.load(Ordering::Acquire) == 0 {
            return;
        }
        let span = last_blk.saturating_sub(first_blk).saturating_add(1);
        if span <= 256 {
            for blk in first_blk..=last_blk {
                self.invalidate(blk);
            }
            return;
        }
        let limit = self.max_per_shard.load(Ordering::Acquire);
        for lock in self.shards.iter() {
            let mut shard = lock.write().unwrap_or_else(|e| e.into_inner());
            if shard.map.is_empty() {
                continue;
            }
            let before = shard.map.len();
            shard.map.retain(|&k, _| k < first_blk || k > last_blk);
            let removed = before - shard.map.len();
            if removed > 0 {
                self.count.fetch_sub(removed, Ordering::AcqRel);
                if shard.map.is_empty()
                    || shard.ring.len() > shard.map.len().saturating_mul(2).max(16)
                {
                    Self::compact_ring_locked(&mut shard, limit);
                }
            }
        }
    }

    /// Synchronizes cached entries covered by `[offset .. offset + src.len())`.
    #[inline]
    fn sync_write_range(&self, offset: u64, src: &[u8]) {
        if src.is_empty() || self.is_empty() {
            return;
        }
        let write_end = offset.saturating_add(src.len() as u64);
        let first_blk = offset / BLOCK_SIZE as u64;
        let last_blk = (write_end - 1) / BLOCK_SIZE as u64;
        let span = last_blk.saturating_sub(first_blk).saturating_add(1);
        if span <= 64 {
            for blk in first_blk..=last_blk {
                let blk_start = blk * BLOCK_SIZE as u64;
                let ov_start = offset.max(blk_start);
                let ov_end = write_end.min(blk_start + BLOCK_SIZE as u64);
                let s_off = (ov_start - offset) as usize;
                let b_off = (ov_start - blk_start) as usize;
                let n = (ov_end - ov_start) as usize;
                self.update_if_present(blk, b_off, &src[s_off..s_off + n]);
            }
        } else {
            self.invalidate_block_range(first_blk, last_blk);
        }
    }

    fn clear(&self) {
        for lock in self.shards.iter() {
            let mut shard = lock.write().unwrap_or_else(|e| e.into_inner());
            let removed = shard.map.len();
            shard.map.clear();
            shard.ring.clear();
            shard.hand = 0;
            if removed > 0 {
                self.count.fetch_sub(removed, Ordering::AcqRel);
            }
        }
    }

    #[inline]
    fn metrics_snapshot(&self) -> crate::metrics::CacheMetrics {
        crate::metrics::CacheShardCounters::snapshot_all(&self.counters)
    }

    #[inline]
    fn reset_metrics(&self) {
        crate::metrics::CacheShardCounters::reset_all(&self.counters);
    }
}

impl MetadataBlockCache {
    const MAX_PER_SHARD: usize = 64; // 16 * 64 * 4 KiB = 4 MiB total cap

    fn new() -> Self {
        Self::with_max_per_shard(Self::MAX_PER_SHARD)
    }
}

/// Synchronizes `MetadataBlockCache` entries covered by `[offset .. offset + src.len())`.
#[inline]
fn sync_block_cache_range(block_cache: &MetadataBlockCache, offset: u64, src: &[u8]) {
    block_cache.sync_write_range(offset, src);
}

impl DataPageCache {
    /// Extents strictly larger than 64 KiB bypass the data page cache to preserve sequential
    /// streaming throughput and prevent large scans from evicting hot random-access pages.
    const MAX_CACHED_EXTENT: usize = MAX_CACHED_EXTENT;

    fn default_capacity_bytes() -> usize {
        if let Ok(val) = std::env::var(FILE_IO_CACHE_MB_ENV)
            && let Ok(mb) = val.trim().parse::<usize>()
        {
            return mb.saturating_mul(1024 * 1024).min(MAX_FILE_IO_CACHE_BYTES);
        }
        DEFAULT_FILE_IO_CACHE_BYTES
    }

    fn blocks_per_shard_for_bytes(bytes: usize) -> usize {
        let clamped = bytes.min(MAX_FILE_IO_CACHE_BYTES);
        if clamped == 0 {
            return 0;
        }
        let total_blocks = clamped / BLOCK_SIZE;
        if total_blocks == 0 {
            0
        } else {
            total_blocks.div_ceil(Self::NUM_SHARDS)
        }
    }

    fn new(capacity_bytes: usize) -> Self {
        Self::with_max_per_shard(Self::blocks_per_shard_for_bytes(capacity_bytes))
    }

    #[inline]
    fn capacity_bytes(&self) -> usize {
        self.max_per_shard
            .load(Ordering::Relaxed)
            .saturating_mul(Self::NUM_SHARDS)
            .saturating_mul(BLOCK_SIZE)
    }

    #[inline]
    fn used_bytes(&self) -> usize {
        self.count
            .load(Ordering::Relaxed)
            .saturating_mul(BLOCK_SIZE)
    }

    fn set_capacity_bytes(&self, bytes: usize) {
        let new_limit = Self::blocks_per_shard_for_bytes(bytes);
        self.max_per_shard.store(new_limit, Ordering::Release);
        if new_limit == 0 {
            self.clear();
            return;
        }
        if self.count.load(Ordering::Acquire) == 0 {
            return;
        }
        for lock in self.shards.iter() {
            let mut shard = lock.write().unwrap_or_else(|e| e.into_inner());
            let mut shard_removed = 0usize;
            while shard.map.len() > new_limit {
                if Self::evict_one_locked(&mut shard, new_limit).is_some() {
                    shard_removed += 1;
                } else {
                    break;
                }
            }
            if shard_removed > 0 {
                self.count.fetch_sub(shard_removed, Ordering::AcqRel);
                Self::compact_ring_locked(&mut shard, new_limit);
            }
        }
    }
}

/// Advises the kernel to drop cached clean pages for `[offset, offset + len)` on Linux.
///
/// Used optionally in `NetworkStrict` shared-disk mode when an inode's on-disk `generation`
/// advances to guard against stale client-side page cache entries on NFSv3.
#[inline]
pub(crate) fn posix_fadvise_dontneed(file: &File, offset: u64, len: u64) {
    #[cfg(target_os = "linux")]
    {
        if len == 0 {
            return;
        }
        let off = i64::try_from(offset).unwrap_or(i64::MAX);
        let l = i64::try_from(len).unwrap_or(0);
        // SAFETY: `posix_fadvise` is advisory and safe on any valid open descriptor.
        unsafe {
            let _ = libc::posix_fadvise(
                std::os::unix::io::AsRawFd::as_raw_fd(file),
                off as libc::off_t,
                l as libc::off_t,
                libc::POSIX_FADV_DONTNEED,
            );
        }
    }
    #[cfg(not(target_os = "linux"))]
    {
        let _ = (file, offset, len);
    }
}

/// On-demand bitmap mirror for [`FileBacking`].
///
/// Read-only mounts and read-write images whose bitmaps exceed `lazy_bitmap_threshold_bytes`
/// defer loading the contiguous bitmap buffer until a mutation or contiguous slice request,
/// keeping mount-time RSS at `0` bytes and serving point queries (`is_bit_set`) and scans
/// (`for_each_page`) via 4 KiB blocks and [`MetadataBlockCache`].
pub(crate) struct LazyBitmapMirror {
    start_block: u64,
    offset: u64,
    len: usize,
    buf: OnceLock<Vec<u8>>,
    init_lock: Mutex<()>,
}

impl LazyBitmapMirror {
    #[allow(dead_code)]
    pub(crate) fn empty() -> Self {
        Self {
            start_block: 0,
            offset: 0,
            len: 0,
            buf: OnceLock::new(),
            init_lock: Mutex::new(()),
        }
    }

    fn new_eager(start_block: u64, offset: u64, buf: Vec<u8>) -> Self {
        let len = buf.len();
        let lock = OnceLock::new();
        let _ = lock.set(buf);
        Self {
            start_block,
            offset,
            len,
            buf: lock,
            init_lock: Mutex::new(()),
        }
    }

    pub(crate) fn new_lazy(start_block: u64, offset: u64, len: usize) -> Self {
        Self {
            start_block,
            offset,
            len,
            buf: OnceLock::new(),
            init_lock: Mutex::new(()),
        }
    }

    #[inline]
    fn offset(&self) -> u64 {
        self.offset
    }

    #[inline]
    fn len(&self) -> usize {
        self.len
    }

    #[inline]
    fn is_empty(&self) -> bool {
        self.len == 0
    }

    #[inline]
    fn resident_len(&self) -> usize {
        self.buf.get().map_or(0, Vec::len)
    }

    fn get_or_load(&self, file: &File) -> io::Result<&[u8]> {
        if let Some(v) = self.buf.get() {
            return Ok(v.as_slice());
        }
        let _guard = self.init_lock.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(v) = self.buf.get() {
            return Ok(v.as_slice());
        }
        let mut v = vec![0u8; self.len];
        file_read_exact_at(file, self.offset, &mut v)?;
        let _ = self.buf.set(v);
        Ok(self.buf.get().expect("OnceLock initialized").as_slice())
    }

    fn get_mut_or_load(&mut self, file: &File) -> io::Result<&mut [u8]> {
        if self.buf.get().is_none() {
            let mut v = vec![0u8; self.len];
            file_read_exact_at(file, self.offset, &mut v)?;
            let _ = self.buf.set(v);
        }
        Ok(self
            .buf
            .get_mut()
            .expect("OnceLock initialized")
            .as_mut_slice())
    }

    fn sync_overlap(&mut self, write_offset: u64, src: &[u8]) {
        let Some(mirror) = self.buf.get_mut() else {
            return;
        };
        if mirror.is_empty() {
            return;
        }
        let write_end = write_offset.saturating_add(src.len() as u64);
        let m_end = self.offset.saturating_add(mirror.len() as u64);
        let ov_start = write_offset.max(self.offset);
        let ov_end = write_end.min(m_end);
        if ov_start < ov_end {
            let s_off = (ov_start - write_offset) as usize;
            let m_off = (ov_start - self.offset) as usize;
            let n = (ov_end - ov_start) as usize;
            mirror[m_off..m_off + n].copy_from_slice(&src[s_off..s_off + n]);
        }
    }

    fn is_bit_set(
        &self,
        file: &File,
        block_cache: &MetadataBlockCache,
        bit_idx: usize,
    ) -> io::Result<bool> {
        let byte_idx = bit_idx / 8;
        if byte_idx >= self.len {
            return Ok(false);
        }
        let mask = 1u8 << (bit_idx % 8);
        if let Some(buf) = self.buf.get() {
            return Ok((buf[byte_idx] & mask) != 0);
        }
        let page_idx = byte_idx / BLOCK_SIZE;
        let in_page = byte_idx % BLOCK_SIZE;
        let blk_id = self.start_block + page_idx as u64;
        if let Some(arc_blk) = block_cache.get(blk_id) {
            return Ok((arc_blk[in_page] & mask) != 0);
        }
        let mut page = [0u8; BLOCK_SIZE];
        let page_off = self.offset + (page_idx * BLOCK_SIZE) as u64;
        let avail = self.len - page_idx * BLOCK_SIZE;
        if avail >= BLOCK_SIZE {
            file_read_exact_at(file, page_off, &mut page)?;
            let byte_val = page[in_page];
            block_cache.insert(blk_id, Arc::new(page));
            Ok((byte_val & mask) != 0)
        } else {
            file_read_exact_at(file, page_off, &mut page[..avail])?;
            Ok((page[in_page] & mask) != 0)
        }
    }

    fn for_each_page<F>(
        &self,
        file: &File,
        block_cache: &MetadataBlockCache,
        mut f: F,
    ) -> io::Result<()>
    where
        F: FnMut(&[u8]),
    {
        if self.len == 0 {
            return Ok(());
        }
        if let Some(buf) = self.buf.get() {
            f(buf.as_slice());
            return Ok(());
        }
        let mut page = [0u8; BLOCK_SIZE];
        let mut pos = 0usize;
        let mut page_idx = 0u64;
        while pos < self.len {
            let chunk_len = (self.len - pos).min(BLOCK_SIZE);
            let blk_id = self.start_block + page_idx;
            if chunk_len == BLOCK_SIZE
                && let Some(arc_blk) = block_cache.get(blk_id)
            {
                f(&arc_blk[..]);
            } else {
                file_read_exact_at(file, self.offset + pos as u64, &mut page[..chunk_len])?;
                f(&page[..chunk_len]);
            }
            pos += chunk_len;
            page_idx += 1;
        }
        Ok(())
    }
}

/// Positional `pread`/`pwrite` storage engine with write-through bitmap/WAL mirrors,
/// a bounded 4 MiB metadata block cache, and a configurable 64-shard user-space data page cache.
/// Never calls `mmap()`.
pub(crate) struct FileBacking {
    file: File,
    len: usize,
    read_only: bool,
    synced_len: AtomicU64,
    needs_full_sync: AtomicBool,
    lazy_bitmap_threshold_bytes: usize,
    inode_bitmap: LazyBitmapMirror,
    data_bitmap: LazyBitmapMirror,
    ro_allocated_inodes: OnceLock<u64>,
    journal_off: u64,
    journal_buf: Vec<u8>,
    data_off: u64,
    block_cache: MetadataBlockCache,
    data_cache: DataPageCache,
    metrics: Option<Arc<crate::metrics::DiskMetrics>>,
    metadata_crc: bool,
}

impl FileBacking {
    /// Opens a `FileBacking` over an existing or newly sized `File`.
    /// Call [`Self::configure_regions`] once the `SuperBlock` is known so bitmaps and the
    /// optional journal ring are loaded into their write-through mirrors.
    pub(crate) fn new(file: File, len: usize) -> Self {
        Self::with_read_only(file, len, false)
    }

    /// Opens a read-only `FileBacking` over a read-only `File` handle.
    pub(crate) fn new_read_only(file: File, len: usize) -> Self {
        Self::with_read_only(file, len, true)
    }

    fn with_read_only(file: File, len: usize, read_only: bool) -> Self {
        Self {
            file,
            len,
            read_only,
            synced_len: AtomicU64::new(len as u64),
            needs_full_sync: AtomicBool::new(false),
            lazy_bitmap_threshold_bytes: default_lazy_bitmap_threshold_bytes(),
            inode_bitmap: LazyBitmapMirror::empty(),
            data_bitmap: LazyBitmapMirror::empty(),
            ro_allocated_inodes: OnceLock::new(),
            journal_off: 0,
            journal_buf: Vec::new(),
            data_off: 0,
            block_cache: MetadataBlockCache::new(),
            data_cache: DataPageCache::new(DataPageCache::default_capacity_bytes()),
            metrics: None,
            metadata_crc: false,
        }
    }

    fn init_bitmap_mirror(
        file: &File,
        file_len: usize,
        start_block: u64,
        blocks: u64,
        read_only: bool,
        threshold_bytes: usize,
        label: &str,
    ) -> io::Result<LazyBitmapMirror> {
        let off = start_block
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("{label} bitmap offset overflow")))?;
        let len = (blocks as usize)
            .checked_mul(BLOCK_SIZE)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("{label} bitmap length overflow")))?;
        let end = usize::try_from(off)
            .ok()
            .and_then(|o| o.checked_add(len))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidData, format!("{label} bitmap range overflow")))?;
        if end > file_len {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                format!("{label} bitmap region exceeds image size"),
            ));
        }
        if should_preload_bitmap_eagerly(read_only, len, threshold_bytes) {
            let mut buf = vec![0u8; len];
            file_read_exact_at(file, off, &mut buf)?;
            Ok(LazyBitmapMirror::new_eager(start_block, off, buf))
        } else {
            Ok(LazyBitmapMirror::new_lazy(start_block, off, len))
        }
    }

    /// Configures bitmap regions (eager or lazy on-demand 4 KiB paged) and the optional journal
    /// mirror from disk.
    pub(crate) fn configure_regions(&mut self, sb: &SuperBlock) -> io::Result<()> {
        let ib_mirror = Self::init_bitmap_mirror(
            &self.file,
            self.len,
            sb.inode_bitmap_block,
            sb.inode_bitmap_blocks(),
            self.read_only,
            self.lazy_bitmap_threshold_bytes,
            "inode",
        )?;
        let db_mirror = Self::init_bitmap_mirror(
            &self.file,
            self.len,
            sb.data_bitmap_block,
            sb.data_bitmap_blocks(),
            self.read_only,
            self.lazy_bitmap_threshold_bytes,
            "data",
        )?;

        let (j_off, jb) = if sb.has_journal_layout() {
            let off = sb
                .journal_header_block()
                .checked_mul(BLOCK_SIZE as u64)
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "journal offset overflow")
                })?;
            let len = (crate::journal::JOURNAL_RESERVED_BLOCKS as usize) * BLOCK_SIZE;
            let end = usize::try_from(off)
                .ok()
                .and_then(|o| o.checked_add(len))
                .ok_or_else(|| {
                    io::Error::new(io::ErrorKind::InvalidData, "journal range overflow")
                })?;
            if end > self.len {
                return Err(io::Error::new(
                    io::ErrorKind::UnexpectedEof,
                    "journal region exceeds image size",
                ));
            }
            if self.read_only {
                // Read-only mounts verify WAL cleanliness without retaining a 132 KiB mirror.
                (off, Vec::new())
            } else {
                let mut buf = vec![0u8; len];
                file_read_exact_at(&self.file, off, &mut buf)?;
                (off, buf)
            }
        } else {
            (0, Vec::new())
        };

        self.inode_bitmap = ib_mirror;
        self.data_bitmap = db_mirror;
        self.ro_allocated_inodes = OnceLock::new();
        self.journal_off = j_off;
        self.journal_buf = jb;
        self.data_off = sb.data_block_start.saturating_mul(BLOCK_SIZE as u64);
        self.block_cache.clear();
        self.data_cache.clear();
        Ok(())
    }

    /// Synchronizes an arbitrary byte write with the in-memory mirrors, metadata block cache,
    /// and user-space data page cache.
    fn sync_mirrors_on_write(&mut self, offset: u64, src: &[u8]) {
        let write_end = offset.saturating_add(src.len() as u64);

        if self.data_off == 0 || offset < self.data_off {
            self.inode_bitmap.sync_overlap(offset, src);
            self.data_bitmap.sync_overlap(offset, src);
            if !self.journal_buf.is_empty() {
                let m_end = self.journal_off.saturating_add(self.journal_buf.len() as u64);
                let ov_start = offset.max(self.journal_off);
                let ov_end = write_end.min(m_end);
                if ov_start < ov_end {
                    let s_off = (ov_start - offset) as usize;
                    let m_off = (ov_start - self.journal_off) as usize;
                    let n = (ov_end - ov_start) as usize;
                    self.journal_buf[m_off..m_off + n].copy_from_slice(&src[s_off..s_off + n]);
                }
            }
        }

        // Keep cached 4 KiB metadata and data blocks coherent with [offset..write_end).
        if !src.is_empty() {
            self.block_cache.sync_write_range(offset, src);
            self.data_cache.sync_write_range(offset, src);
        }
    }
}

/// Computes the clamped dirty byte range `[byte_start..byte_end)` within a bitmap slice
/// of length `slice_len` covering bit indices `[start_bit..start_bit + bit_count)`.
#[inline]
pub(crate) fn dirty_byte_range_for_bits(
    slice_len: usize,
    start_bit: usize,
    bit_count: usize,
) -> (usize, usize) {
    if bit_count == 0 {
        return (0, 0);
    }
    let byte_start = start_bit / 8;
    let byte_end = start_bit.saturating_add(bit_count).div_ceil(8);
    (byte_start.min(slice_len), byte_end.min(slice_len))
}

/// Mutable bitmap slice guard that writes dirty bytes through to disk under [`StorageMode::FileIo`]
/// and is a zero-cost wrapper around `&mut [u8]` under [`StorageMode::Mmap`].
pub(crate) struct BitmapSliceMut<'a> {
    slice: &'a mut [u8],
    file_writeback: Option<(&'a File, u64, &'a MetadataBlockCache)>,
    /// Optional narrowed dirty byte range `[start..end)` within `slice`.
    /// `None` flushes the entire bitmap span if mutated; callers should call [`Self::flush_writeback`]
    /// explicitly to propagate I/O errors.
    dirty_range: Option<(usize, usize)>,
}

impl BitmapSliceMut<'_> {
    /// Marks the entire bitmap slice as dirty for writeback.
    #[inline]
    pub(crate) fn set_dirty_full(&mut self) {
        self.dirty_range = Some((0, self.slice.len()));
    }

    /// Narrows the `FileIo` writeback on flush to the byte range covering bit indices `[start_bit..start_bit + bit_count)`.
    #[inline]
    pub(crate) fn set_dirty_bits(&mut self, start_bit: usize, bit_count: usize) {
        let (s, e) = dirty_byte_range_for_bits(self.slice.len(), start_bit, bit_count);
        self.dirty_range = Some((s, e));
    }

    /// Explicitly flushes the dirty bitmap bytes to disk under [`StorageMode::FileIo`],
    /// rolls back the in-memory bitmap mirror if `pwrite` fails, synchronizes
    /// [`MetadataBlockCache`] on success, and marks the guard clean so `Drop` is a no-op.
    pub(crate) fn flush_writeback(&mut self) -> io::Result<()> {
        let dirty = self.dirty_range.replace((0, 0));
        let Some((file, offset, block_cache)) = self.file_writeback else {
            return Ok(());
        };
        let (s, e) = match dirty {
            Some((s, e)) if s < e && e <= self.slice.len() => (s, e),
            Some(_) => return Ok(()),
            None => (0, self.slice.len()),
        };
        if s >= e {
            return Ok(());
        }
        let abs_off = offset + s as u64;
        if let Err(err) = file_write_all_at(file, abs_off, &self.slice[s..e]) {
            let _ = file_read_exact_at(file, abs_off, &mut self.slice[s..e]);
            return Err(err);
        }
        sync_block_cache_range(block_cache, abs_off, &self.slice[s..e]);
        Ok(())
    }
}

impl Deref for BitmapSliceMut<'_> {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.slice
    }
}

impl DerefMut for BitmapSliceMut<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        self.slice
    }
}

impl Drop for BitmapSliceMut<'_> {
    fn drop(&mut self) {
        let has_explicit_dirty = matches!(self.dirty_range, Some((s, e)) if s < e);
        let _ = self.flush_writeback();
        debug_assert!(
            !has_explicit_dirty || std::thread::panicking(),
            "BitmapSliceMut dropped with unflushed dirty range; call flush_writeback() explicitly"
        );
    }
}

#[derive(Clone, Copy)]
enum JournalWriteback {
    /// Flush the full 132 KiB journal region (e.g. `format_journal`).
    Full,
    /// Read-only / clean access; do not write anything on drop.
    None,
    /// Flush only the 64-byte journal header (`[0..JOURNAL_HEADER_LEN]`) on reset/checkpoint.
    HeaderOnly,
    /// Flush only the 64-byte journal header (`[0..JOURNAL_HEADER_LEN]`) on Strict WAL commit
    /// after frame + wrap-pad bytes have already reached durable storage.
    HeaderCommit,
    /// Flush the ring-offset-0 tombstone `[block_size..block_size + tombstone_len]` AND the
    /// 64-byte header reset (`[0..JOURNAL_HEADER_LEN]`).
    HeaderAndTombstone { block_size: usize, tombstone_len: usize },
    /// Flush ONLY the newly appended WAL frame (and optional wrap-around zeroed tail),
    /// leaving the journal header untouched on disk until barrier #1 completes.
    FrameOnly {
        block_size: usize,
        frame_start: usize,
        frame_end: usize,
        wrap_pad_start: Option<usize>,
    },
    /// Flush the appended WAL frame (plus any wrap-around zeroed tail) followed by the
    /// 64-byte journal header (non-Strict / deferred group-commit fast path).
    Append {
        block_size: usize,
        frame_start: usize,
        frame_end: usize,
        wrap_pad_start: Option<usize>,
    },
}

/// Returns `true` when `JournalWriteback::Append` can safely coalesce the journal header
/// block and newly appended WAL frame into a single `pwrite` syscall without rewriting
/// earlier committed frames in the ring.
#[inline]
pub(crate) fn journal_append_can_coalesce_header_and_frame(
    block_size: usize,
    frame_start: usize,
    frame_end: usize,
    total_len: usize,
) -> bool {
    frame_start == 0
        && frame_end > 0
        && block_size
            .checked_add(frame_end)
            .is_some_and(|abs_e| abs_e <= total_len)
}

/// Mutable WAL region guard that writes the modified journal bytes back to disk under
/// [`StorageMode::FileIo`] and is a zero-cost slice wrapper under [`StorageMode::Mmap`].
pub(crate) struct JournalRegionMut<'a> {
    slice: &'a mut [u8],
    file_writeback: Option<(&'a File, u64)>,
    writeback: JournalWriteback,
}

impl JournalRegionMut<'_> {
    /// Marks this borrow as clean so flushing/dropping performs zero `pwrite` syscalls.
    #[inline]
    pub(crate) fn mark_clean(&mut self) {
        self.writeback = JournalWriteback::None;
    }

    /// Marks the entire journal region for writeback (e.g. initial formatting or raw tests).
    #[inline]
    pub(crate) fn mark_full(&mut self) {
        self.writeback = JournalWriteback::Full;
    }

    /// Narrows the `FileIo` writeback to only the 64-byte journal header on reset/checkpoint.
    #[inline]
    pub(crate) fn mark_header_only(&mut self) {
        self.writeback = JournalWriteback::HeaderOnly;
    }

    /// Narrows the `FileIo` writeback to only the 64-byte journal header for Strict WAL commit.
    #[inline]
    pub(crate) fn mark_header_commit(&mut self) {
        self.writeback = JournalWriteback::HeaderCommit;
    }

    /// Narrows the `FileIo` writeback to the ring-offset-0 tombstone and journal header reset.
    #[inline]
    pub(crate) fn mark_header_and_tombstone(&mut self, block_size: usize, tombstone_len: usize) {
        self.writeback = JournalWriteback::HeaderAndTombstone {
            block_size,
            tombstone_len,
        };
    }

    /// Narrows the `FileIo` writeback to ONLY the frame + wrap-pad bytes (no header commit yet).
    #[inline]
    pub(crate) fn mark_append_frame_only(
        &mut self,
        block_size: usize,
        written: Option<(u64, u64)>,
        wrap_pad_start: Option<u64>,
    ) {
        let (frame_start, frame_end) = match written {
            Some((s, e)) if e > s => (s as usize, e as usize),
            _ => (0, 0),
        };
        self.writeback = JournalWriteback::FrameOnly {
            block_size,
            frame_start,
            frame_end,
            wrap_pad_start: wrap_pad_start.map(|p| p as usize),
        };
    }

    /// Narrows the `FileIo` writeback to the newly appended WAL frame (and optional
    /// wrap-around zeroed tail) followed by the 64-byte journal header.
    #[inline]
    pub(crate) fn mark_append_written(
        &mut self,
        block_size: usize,
        written: Option<(u64, u64)>,
        wrap_pad_start: Option<u64>,
    ) {
        let (frame_start, frame_end) = match written {
            Some((s, e)) if e > s => (s as usize, e as usize),
            _ => (0, 0),
        };
        self.writeback = JournalWriteback::Append {
            block_size,
            frame_start,
            frame_end,
            wrap_pad_start: wrap_pad_start.map(|p| p as usize),
        };
    }

    /// Explicitly writes any pending WAL bytes through to disk under [`StorageMode::FileIo`],
    /// rolls back affected in-memory journal mirror bytes on `pwrite` failure, and marks
    /// the guard clean so `Drop` is a no-op.
    pub(crate) fn flush_writeback(&mut self) -> io::Result<()> {
        let wb = std::mem::replace(&mut self.writeback, JournalWriteback::None);
        #[cfg(test)]
        if matches!(
            wb,
            JournalWriteback::HeaderOnly | JournalWriteback::HeaderAndTombstone { .. }
        ) {
            record_storage_trace(StorageTraceEvent::JournalHeaderReset);
        }
        let Some((file, offset)) = self.file_writeback else {
            return Ok(());
        };
        let total_len = self.slice.len();
        let hdr_len = crate::journal::JOURNAL_HEADER_LEN.min(total_len);
        let rollback_append = |slice: &mut [u8],
                               block_size: usize,
                               frame_start: usize,
                               frame_end: usize,
                               wrap_pad_start: Option<usize>| {
            if let Some(pad) = wrap_pad_start {
                let abs_s = block_size.saturating_add(pad);
                if abs_s < total_len {
                    let _ = file_read_exact_at(file, offset + abs_s as u64, &mut slice[abs_s..]);
                }
            }
            if frame_end > frame_start {
                let abs_s = block_size.saturating_add(frame_start);
                let abs_e = block_size.saturating_add(frame_end).min(total_len);
                if abs_s < abs_e {
                    let _ =
                        file_read_exact_at(file, offset + abs_s as u64, &mut slice[abs_s..abs_e]);
                }
            }
            if hdr_len > 0 {
                let _ = file_read_exact_at(file, offset, &mut slice[..hdr_len]);
            }
        };
        match wb {
            JournalWriteback::None => Ok(()),
            JournalWriteback::Full => {
                if let Err(err) = file_write_all_at(file, offset, self.slice) {
                    let _ = file_read_exact_at(file, offset, self.slice);
                    return Err(err);
                }
                Ok(())
            }
            JournalWriteback::HeaderOnly | JournalWriteback::HeaderCommit => {
                if hdr_len > 0
                    && let Err(err) = file_write_all_at(file, offset, &self.slice[..hdr_len])
                {
                    let _ = file_read_exact_at(file, offset, &mut self.slice[..hdr_len]);
                    return Err(err);
                }
                Ok(())
            }
            JournalWriteback::HeaderAndTombstone {
                block_size,
                tombstone_len,
            } => {
                let tomb_s = block_size;
                let tomb_e = tomb_s.saturating_add(tombstone_len).min(total_len);
                if tomb_s < tomb_e
                    && let Err(err) =
                        file_write_all_at(file, offset + tomb_s as u64, &self.slice[tomb_s..tomb_e])
                {
                    let _ =
                        file_read_exact_at(file, offset + tomb_s as u64, &mut self.slice[tomb_s..tomb_e]);
                    return Err(err);
                }
                if hdr_len > 0
                    && let Err(err) = file_write_all_at(file, offset, &self.slice[..hdr_len])
                {
                    let _ = file_read_exact_at(file, offset, &mut self.slice[..hdr_len]);
                    return Err(err);
                }
                Ok(())
            }
            JournalWriteback::FrameOnly {
                block_size,
                frame_start,
                frame_end,
                wrap_pad_start,
            } => {
                if let Some(pad) = wrap_pad_start {
                    let abs_s = block_size.saturating_add(pad);
                    if abs_s < total_len
                        && let Err(err) =
                            file_write_all_at(file, offset + abs_s as u64, &self.slice[abs_s..])
                    {
                        rollback_append(
                            self.slice,
                            block_size,
                            frame_start,
                            frame_end,
                            wrap_pad_start,
                        );
                        return Err(err);
                    }
                }
                if frame_end > frame_start {
                    let abs_s = block_size.saturating_add(frame_start);
                    let abs_e = block_size.saturating_add(frame_end).min(total_len);
                    if abs_s < abs_e
                        && let Err(err) = file_write_all_at(
                            file,
                            offset + abs_s as u64,
                            &self.slice[abs_s..abs_e],
                        )
                    {
                        rollback_append(
                            self.slice,
                            block_size,
                            frame_start,
                            frame_end,
                            wrap_pad_start,
                        );
                        return Err(err);
                    }
                }
                Ok(())
            }
            JournalWriteback::Append {
                block_size,
                frame_start,
                frame_end,
                wrap_pad_start,
            } => {
                // 1. Write zeroed wrap tail (if wrap occurred) before advancing head.
                if let Some(pad) = wrap_pad_start {
                    let abs_s = block_size.saturating_add(pad);
                    if abs_s < total_len
                        && let Err(err) =
                            file_write_all_at(file, offset + abs_s as u64, &self.slice[abs_s..])
                    {
                        rollback_append(
                            self.slice,
                            block_size,
                            frame_start,
                            frame_end,
                            wrap_pad_start,
                        );
                        return Err(err);
                    }
                }
                // 2. Write the appended frame + header. When the frame starts at ring offset 0
                //    (clean mount, checkpointed ring, or wrap-around), coalesce header + frame
                //    into one contiguous `pwrite`; otherwise write frame first, then 64B header.
                if journal_append_can_coalesce_header_and_frame(
                    block_size,
                    frame_start,
                    frame_end,
                    total_len,
                ) {
                    let abs_e = block_size + frame_end;
                    if let Err(err) = file_write_all_at(file, offset, &self.slice[..abs_e]) {
                        rollback_append(
                            self.slice,
                            block_size,
                            frame_start,
                            frame_end,
                            wrap_pad_start,
                        );
                        return Err(err);
                    }
                    return Ok(());
                }
                if frame_end > frame_start {
                    let abs_s = block_size.saturating_add(frame_start);
                    let abs_e = block_size.saturating_add(frame_end).min(total_len);
                    if abs_s < abs_e
                        && let Err(err) = file_write_all_at(
                            file,
                            offset + abs_s as u64,
                            &self.slice[abs_s..abs_e],
                        )
                    {
                        rollback_append(
                            self.slice,
                            block_size,
                            frame_start,
                            frame_end,
                            wrap_pad_start,
                        );
                        return Err(err);
                    }
                }
                // 3. Write the 64-byte journal header committing the new `head` cursor.
                if hdr_len > 0
                    && let Err(err) = file_write_all_at(file, offset, &self.slice[..hdr_len])
                {
                    rollback_append(
                        self.slice,
                        block_size,
                        frame_start,
                        frame_end,
                        wrap_pad_start,
                    );
                    return Err(err);
                }
                Ok(())
            }
        }
    }
}

impl Deref for JournalRegionMut<'_> {
    type Target = [u8];

    #[inline]
    fn deref(&self) -> &[u8] {
        self.slice
    }
}

impl DerefMut for JournalRegionMut<'_> {
    #[inline]
    fn deref_mut(&mut self) -> &mut [u8] {
        self.slice
    }
}

impl Drop for JournalRegionMut<'_> {
    fn drop(&mut self) {
        let pending = !matches!(self.writeback, JournalWriteback::None);
        let _ = self.flush_writeback();
        debug_assert!(
            !pending || std::thread::panicking(),
            "JournalRegionMut dropped with unflushed dirty writeback; call flush_writeback() explicitly"
        );
    }
}

/// Classification of low-level storage operations for read-only policy enforcement.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StorageOpKind {
    Read,
    Write,
    BitmapRead,
    BitmapWrite,
    JournalRead,
    JournalWrite,
    Flush,
}

/// Returns `true` when `op` is permitted under the given `read_only` mount flag.
///
/// Read-only mounts permit reads and suppress/reject every mutating operation and flush.
#[inline]
pub(crate) const fn storage_op_permitted(read_only: bool, op: StorageOpKind) -> bool {
    match op {
        StorageOpKind::Read | StorageOpKind::BitmapRead | StorageOpKind::JournalRead => true,
        StorageOpKind::Write
        | StorageOpKind::BitmapWrite
        | StorageOpKind::JournalWrite
        | StorageOpKind::Flush => !read_only,
    }
}

/// Returns `true` when zero-copy mmap slicing is available for `(mode, read_only)`.
#[inline]
pub(crate) const fn storage_mmap_zero_copy_permitted(mode: StorageMode, _read_only: bool) -> bool {
    matches!(mode, StorageMode::Mmap)
}

/// Strategy chosen by `FileBacking` for [`ImageBacking::flush_range`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FileIoRangeSyncStrategy {
    Noop,
    FullSyncData,
}

/// Pure policy selector determining [`ImageBacking::flush_range`] behavior under
/// `StorageMode::FileIo`.
///
/// Even on Linux, synchronous `DurabilityMode::Strict` / WAL range flushes MUST invoke full
/// `sync_data()` rather than `sync_file_range(2)`, because `sync_file_range(2)` neither commits
/// host-filesystem sparse extent metadata nor issues storage write-cache `FLUSH`/`FUA` barriers.
#[inline]
pub(crate) const fn select_file_io_range_sync(
    _is_linux: bool,
    read_only: bool,
    _needs_full_sync: bool,
    _file_len: u64,
    _synced_len: u64,
    _offset: u64,
    len: u64,
) -> FileIoRangeSyncStrategy {
    if read_only || len == 0 {
        return FileIoRangeSyncStrategy::Noop;
    }
    FileIoRangeSyncStrategy::FullSyncData
}

/// Thin read-write memory-map wrapper carrying optional runtime metrics for `storage_sync` timing.
pub(crate) struct TrackedMmap {
    mmap: MmapMut,
    metrics: Option<Arc<crate::metrics::DiskMetrics>>,
    metadata_crc: bool,
}

impl TrackedMmap {
    #[inline]
    fn new(mmap: MmapMut, metrics: Option<Arc<crate::metrics::DiskMetrics>>) -> Self {
        Self {
            mmap,
            metrics,
            metadata_crc: false,
        }
    }
}

impl Deref for TrackedMmap {
    type Target = MmapMut;

    #[inline]
    fn deref(&self) -> &MmapMut {
        &self.mmap
    }
}

impl DerefMut for TrackedMmap {
    #[inline]
    fn deref_mut(&mut self) -> &mut MmapMut {
        &mut self.mmap
    }
}

/// Thin read-only memory-map wrapper carrying the `metadata_crc` layout mode flag.
pub(crate) struct TrackedReadOnlyMmap {
    mmap: Mmap,
    metadata_crc: bool,
}

impl TrackedReadOnlyMmap {
    #[inline]
    fn new(mmap: Mmap) -> Self {
        Self {
            mmap,
            metadata_crc: false,
        }
    }
}

impl Deref for TrackedReadOnlyMmap {
    type Target = Mmap;

    #[inline]
    fn deref(&self) -> &Mmap {
        &self.mmap
    }
}

/// Unified container backing supporting zero-copy read-write `Mmap`, `PROT_READ`
/// `MmapReadOnly`, or pure `pread`/`pwrite` `FileIo`.
pub(crate) enum ImageBacking {
    Mmap(TrackedMmap),
    MmapReadOnly(TrackedReadOnlyMmap),
    File(Box<FileBacking>),
}

enum ValidatedFileJournalOp<'a> {
    SetInodeBit {
        byte_idx: usize,
        mask: u8,
        allocated: bool,
    },
    SetDataBit {
        byte_idx: usize,
        mask: u8,
        allocated: bool,
    },
    SetDataBitRange {
        start_bit: usize,
        count: usize,
        allocated: bool,
    },
    WriteInode {
        abs_off: usize,
        data: &'a [u8],
    },
    WriteBlockSlice {
        abs_off: usize,
        block_id: u64,
        slice_off: usize,
        data: &'a [u8],
    },
}

impl ImageBacking {
    #[inline]
    fn read_only_error() -> io::Error {
        io::Error::new(
            io::ErrorKind::PermissionDenied,
            "filesystem is mounted read-only",
        )
    }

    /// Creates a read-write [`ImageBacking`] for the requested [`StorageMode`].
    pub(crate) fn open(file: &File, mode: StorageMode) -> io::Result<Self> {
        match mode {
            StorageMode::Mmap => {
                // SAFETY: caller holds exclusive advisory lock on `file` and validates geometry.
                let mmap = unsafe { MmapOptions::new().map_mut(file)? };
                Ok(Self::Mmap(TrackedMmap::new(mmap, None)))
            }
            StorageMode::FileIo => {
                let len = usize::try_from(file.metadata()?.len()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "image size overflows usize")
                })?;
                let cloned = file.try_clone()?;
                Ok(Self::File(Box::new(FileBacking::new(cloned, len))))
            }
        }
    }

    #[inline]
    pub(crate) fn set_metrics(&mut self, metrics: Arc<crate::metrics::DiskMetrics>) {
        match self {
            Self::Mmap(m) => m.metrics = Some(metrics),
            Self::File(fb) => fb.metrics = Some(metrics),
            Self::MmapReadOnly(_) => {}
        }
    }

    #[inline]
    fn metrics_clone(&self) -> Option<Arc<crate::metrics::DiskMetrics>> {
        match self {
            Self::Mmap(m) => m.metrics.clone(),
            Self::File(fb) => fb.metrics.clone(),
            Self::MmapReadOnly(_) => None,
        }
    }

    /// Creates a read-only [`ImageBacking`] for the requested [`StorageMode`].
    ///
    /// - Under [`StorageMode::Mmap`]: maps `file` with `PROT_READ` (`memmap2::Mmap`), working
    ///   on `0444` read-only image files while keeping true zero-copy slicing intact.
    /// - Under [`StorageMode::FileIo`]: opens a read-only `FileBacking` backed by `pread(2)`.
    pub(crate) fn open_read_only(file: &File, mode: StorageMode) -> io::Result<Self> {
        match mode {
            StorageMode::Mmap => {
                // SAFETY: caller holds shared advisory lock (`F_RDLCK`) on `file` and validates geometry.
                let mmap = unsafe { MmapOptions::new().map(file)? };
                Ok(Self::MmapReadOnly(TrackedReadOnlyMmap::new(mmap)))
            }
            StorageMode::FileIo => {
                let len = usize::try_from(file.metadata()?.len()).map_err(|_| {
                    io::Error::new(io::ErrorKind::InvalidData, "image size overflows usize")
                })?;
                let cloned = file.try_clone()?;
                Ok(Self::File(Box::new(FileBacking::new_read_only(
                    cloned, len,
                ))))
            }
        }
    }

    #[inline]
    pub(crate) fn set_metadata_crc(&mut self, enabled: bool) {
        match self {
            Self::Mmap(m) => m.metadata_crc = enabled,
            Self::MmapReadOnly(m) => m.metadata_crc = enabled,
            Self::File(fb) => fb.metadata_crc = enabled,
        }
    }

    #[inline]
    pub(crate) fn metadata_crc(&self) -> bool {
        match self {
            Self::Mmap(m) => m.metadata_crc,
            Self::MmapReadOnly(m) => m.metadata_crc,
            Self::File(fb) => fb.metadata_crc,
        }
    }

    #[inline]
    pub(crate) fn ptrs_per_block(&self) -> usize {
        if self.metadata_crc() {
            crate::inode::PTRS_PER_BLOCK_CRC
        } else {
            crate::inode::PTRS_PER_BLOCK
        }
    }

    #[inline]
    pub(crate) fn dir_block_data_limit(&self) -> usize {
        if self.metadata_crc() {
            crate::directory::DIR_BLOCK_DATA_LIMIT_CRC
        } else {
            BLOCK_SIZE
        }
    }

    #[inline]
    pub(crate) fn is_read_only(&self) -> bool {
        match self {
            Self::Mmap(_) => false,
            Self::MmapReadOnly(_) => true,
            Self::File(fb) => fb.read_only,
        }
    }

    /// Returns `true` when [`Self::flush_range`] performs bounded byte-range flushing
    /// (`Mmap` only; `FileIo` requires `sync_data()` for strict crash durability).
    #[inline]
    pub(crate) fn uses_ranged_flush(&self) -> bool {
        matches!(self, Self::Mmap(_))
    }

    #[inline]
    pub(crate) fn mode(&self) -> StorageMode {
        match self {
            Self::Mmap(_) | Self::MmapReadOnly(_) => StorageMode::Mmap,
            Self::File(_) => StorageMode::FileIo,
        }
    }

    #[inline]
    pub(crate) fn len(&self) -> usize {
        match self {
            Self::Mmap(m) => m.len(),
            Self::MmapReadOnly(m) => m.len(),
            Self::File(f) => f.len,
        }
    }

    #[inline]
    pub(crate) fn as_mmap_slice(&self) -> Option<&[u8]> {
        let slice = match self {
            Self::Mmap(m) => Some(&m[..]),
            Self::MmapReadOnly(m) => Some(&m[..]),
            Self::File(_) => None,
        };
        debug_assert_eq!(
            slice.is_some(),
            storage_mmap_zero_copy_permitted(self.mode(), self.is_read_only())
        );
        slice
    }

    /// Configures write-through metadata mirrors (bitmaps + optional WAL) for [`StorageMode::FileIo`].
    /// No-op for [`StorageMode::Mmap`].
    pub(crate) fn configure_regions(&mut self, sb: &SuperBlock) -> io::Result<()> {
        match self {
            Self::Mmap(_) | Self::MmapReadOnly(_) => Ok(()),
            Self::File(f) => f.configure_regions(sb),
        }
    }

    /// Returns `true` when this backing has an active user-space data page cache (`FileIo`
    /// with non-zero cache capacity).
    #[inline]
    pub(crate) fn has_data_page_cache(&self) -> bool {
        match self {
            Self::Mmap(_) | Self::MmapReadOnly(_) => false,
            Self::File(f) => f.data_cache.is_enabled(),
        }
    }

    /// Resizes or disables (`0`) the user-space data page cache under [`StorageMode::FileIo`].
    /// No-op for [`StorageMode::Mmap`].
    pub(crate) fn set_data_cache_capacity_bytes(&self, bytes: usize) {
        if let Self::File(f) = self {
            f.data_cache.set_capacity_bytes(bytes);
        }
    }

    /// Returns the configured user-space data page cache budget in bytes (`0` for `Mmap` or disabled).
    pub(crate) fn data_cache_capacity_bytes(&self) -> usize {
        match self {
            Self::Mmap(_) | Self::MmapReadOnly(_) => 0,
            Self::File(f) => f.data_cache.capacity_bytes(),
        }
    }

    /// Returns the approximate number of bytes currently resident in the user-space data page cache.
    pub(crate) fn data_cache_used_bytes(&self) -> usize {
        match self {
            Self::Mmap(_) | Self::MmapReadOnly(_) => 0,
            Self::File(f) => f.data_cache.used_bytes(),
        }
    }

    /// Non-blocking cache-only read of `[offset..offset + dst.len()]`.
    ///
    /// - Under `Mmap`: copies directly from the memory mapping and returns `Some(Ok(()))`.
    /// - Under `FileIo`: copies from `DataPageCache` if every overlapping 4 KiB block is already
    ///   resident in RAM, returning `Some(Ok(()))`; returns `None` if any block would require a
    ///   blocking `pread` syscall.
    #[inline]
    pub(crate) fn try_read_data_cached_only(
        &self,
        offset: u64,
        dst: &mut [u8],
    ) -> Option<io::Result<()>> {
        if dst.is_empty() {
            return Some(Ok(()));
        }
        let Ok(start) = usize::try_from(offset) else {
            return Some(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "read offset overflow",
            )));
        };
        let Some(end) = start.checked_add(dst.len()) else {
            return Some(Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "read offset overflow",
            )));
        };
        if end > self.len() {
            return Some(Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read past end of image",
            )));
        }
        match self {
            Self::Mmap(m) => {
                dst.copy_from_slice(&m[start..end]);
                Some(Ok(()))
            }
            Self::MmapReadOnly(m) => {
                dst.copy_from_slice(&m[start..end]);
                Some(Ok(()))
            }
            Self::File(fb) => {
                if !fb.data_cache.is_enabled() || dst.len() > DataPageCache::MAX_CACHED_EXTENT {
                    return None;
                }
                let mut cur_off = offset;
                let mut written = 0usize;
                while written < dst.len() {
                    let blk_id = cur_off / BLOCK_SIZE as u64;
                    let in_blk = (cur_off % BLOCK_SIZE as u64) as usize;
                    let take = (dst.len() - written).min(BLOCK_SIZE - in_blk);
                    let dst_slice = &mut dst[written..written + take];
                    if !fb.data_cache.try_copy_into(blk_id, in_blk, dst_slice) {
                        return None;
                    }
                    written += take;
                    cur_off += take as u64;
                }
                Some(Ok(()))
            }
        }
    }

    /// Non-blocking cache-only read of an 8-byte little-endian `u64` slot from a pointer block.
    /// Returns `None` under `FileIo` if the pointer block is not yet cached in `MetadataBlockCache`,
    /// or if `metadata_crc()` is active and verification fails (forcing fallback to checked read).
    #[inline]
    pub(crate) fn try_read_block_ptr_cached_only(
        &self,
        block_id: u64,
        entry_idx: usize,
    ) -> Option<u64> {
        if entry_idx >= self.ptrs_per_block() {
            return Some(0);
        }
        let off = entry_idx * 8;
        let verify_crc = self.metadata_crc();
        if let Some(m) = self.as_mmap_slice() {
            let blk_start = usize::try_from(block_id)
                .ok()
                .and_then(|b| b.checked_mul(BLOCK_SIZE))?;
            let blk_end = blk_start.checked_add(BLOCK_SIZE)?;
            if blk_end > m.len() {
                return Some(0);
            }
            if verify_crc && !crate::inode::verify_indirect_block(&m[blk_start..blk_end]) {
                return None;
            }
            let start = blk_start + off;
            return Some(u64::from_le_bytes(m[start..start + 8].try_into().unwrap()));
        }
        match self {
            Self::File(fb) => fb
                .block_cache
                .read_u64_le_checked(block_id, off, verify_crc)
                .and_then(Result::ok),
            Self::Mmap(_) | Self::MmapReadOnly(_) => unreachable!(),
        }
    }

    /// Reads file payload bytes `[offset..offset + dst.len()]`, using the bounded 64-shard
    /// user-space [`DataPageCache`] under [`StorageMode::FileIo`] for extents up to 64 KiB.
    ///
    /// Larger streaming extents bypass the cache with a single contiguous `pread` to preserve
    /// sequential throughput and prevent large scans from evicting hot random-access pages.
    #[inline]
    pub(crate) fn read_data_cached(&self, offset: u64, dst: &mut [u8]) -> io::Result<()> {
        if dst.is_empty() {
            return Ok(());
        }
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "read offset overflow"))?;
        let end = start
            .checked_add(dst.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "read offset overflow"))?;
        if end > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read past end of image",
            ));
        }
        match self {
            Self::Mmap(m) => {
                dst.copy_from_slice(&m[start..end]);
                Ok(())
            }
            Self::MmapReadOnly(m) => {
                dst.copy_from_slice(&m[start..end]);
                Ok(())
            }
            Self::File(fb) => {
                if !fb.data_cache.is_enabled() || dst.len() > DataPageCache::MAX_CACHED_EXTENT {
                    return file_read_exact_at(&fb.file, offset, dst);
                }
                let mut cur_off = offset;
                let mut written = 0usize;
                while written < dst.len() {
                    let blk_id = cur_off / BLOCK_SIZE as u64;
                    let in_blk = (cur_off % BLOCK_SIZE as u64) as usize;
                    let take = (dst.len() - written).min(BLOCK_SIZE - in_blk);
                    if fb.data_cache.try_copy_into(
                        blk_id,
                        in_blk,
                        &mut dst[written..written + take],
                    ) {
                        written += take;
                        cur_off += take as u64;
                        continue;
                    }

                    let blk_byte_off = blk_id * BLOCK_SIZE as u64;
                    if (blk_byte_off as usize)
                        .checked_add(BLOCK_SIZE)
                        .is_some_and(|e| e <= fb.len)
                    {
                        // Coalesce contiguous missed full blocks in this request into one `pread` syscall.
                        let end_blk_inclusive = (offset + dst.len() as u64 - 1) / BLOCK_SIZE as u64;
                        let mut run_blocks = 1usize;
                        let mut probe_blk = blk_id + 1;
                        while probe_blk <= end_blk_inclusive {
                            let p_byte_off = probe_blk * BLOCK_SIZE as u64;
                            if (p_byte_off as usize)
                                .checked_add(BLOCK_SIZE)
                                .is_some_and(|e| e <= fb.len)
                                && !fb.data_cache.contains(probe_blk)
                            {
                                run_blocks += 1;
                                probe_blk += 1;
                            } else {
                                break;
                            }
                        }

                        if run_blocks == 1 {
                            let mut page = alloc_zeroed_arc_block();
                            let page_buf =
                                Arc::get_mut(&mut page).expect("newly allocated page Arc is unique");
                            file_read_exact_at(&fb.file, blk_byte_off, &mut page_buf[..])?;
                            dst[written..written + take]
                                .copy_from_slice(&page[in_blk..in_blk + take]);
                            fb.data_cache.insert(blk_id, page);
                            written += take;
                            cur_off += take as u64;
                        } else {
                            let mut pages: Vec<Arc<[u8; BLOCK_SIZE]>> =
                                (0..run_blocks).map(|_| alloc_zeroed_arc_block()).collect();
                            file_read_exact_blocks_at(&fb.file, blk_byte_off, &mut pages)?;
                            for (i, page) in pages.into_iter().enumerate() {
                                let rem = dst.len() - written;
                                if rem > 0 {
                                    let p_in_blk = if i == 0 { in_blk } else { 0 };
                                    let step = rem.min(BLOCK_SIZE - p_in_blk);
                                    dst[written..written + step]
                                        .copy_from_slice(&page[p_in_blk..p_in_blk + step]);
                                    written += step;
                                    cur_off += step as u64;
                                }
                                fb.data_cache.insert(blk_id + i as u64, page);
                            }
                        }
                    } else {
                        file_read_exact_at(&fb.file, cur_off, &mut dst[written..written + take])?;
                        written += take;
                        cur_off += take as u64;
                    }
                }
                Ok(())
            }
        }
    }

    /// Reads an exact byte range `[offset..offset + dst.len()]`.
    #[inline]
    pub(crate) fn read_exact_at(&self, offset: u64, dst: &mut [u8]) -> io::Result<()> {
        debug_assert!(storage_op_permitted(
            self.is_read_only(),
            StorageOpKind::Read
        ));
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "read offset overflow"))?;
        let end = start
            .checked_add(dst.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "read offset overflow"))?;
        if end > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "read past end of image",
            ));
        }
        match self {
            Self::Mmap(m) => {
                dst.copy_from_slice(&m[start..end]);
                Ok(())
            }
            Self::MmapReadOnly(m) => {
                dst.copy_from_slice(&m[start..end]);
                Ok(())
            }
            Self::File(f) => file_read_exact_at(&f.file, offset, dst),
        }
    }

    /// Writes `src` at `offset`, keeping mirrors and metadata block cache coherent.
    #[inline]
    pub(crate) fn write_all_at(&mut self, offset: u64, src: &[u8]) -> io::Result<()> {
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::Write) {
            return Err(Self::read_only_error());
        }
        let start = usize::try_from(offset)
            .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "write offset overflow"))?;
        let end = start
            .checked_add(src.len())
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "write offset overflow"))?;
        if end > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "write past end of image",
            ));
        }
        match self {
            Self::Mmap(m) => {
                m[start..end].copy_from_slice(src);
                Ok(())
            }
            Self::MmapReadOnly(_) => Err(Self::read_only_error()),
            Self::File(f) => {
                file_write_all_at(&f.file, offset, src)?;
                f.sync_mirrors_on_write(offset, src);
                Ok(())
            }
        }
    }

    /// Zeroes a single 4 KiB block in place.
    #[inline]
    pub(crate) fn zero_block(&mut self, block_id: u64) -> io::Result<()> {
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::Write) {
            return Err(Self::read_only_error());
        }
        let start = usize::try_from(block_id)
            .ok()
            .and_then(|b| b.checked_mul(BLOCK_SIZE))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "block offset overflow"))?;
        let end = start
            .checked_add(BLOCK_SIZE)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "block offset overflow"))?;
        if end > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "zero_block past end of image",
            ));
        }
        match self {
            Self::Mmap(m) => {
                m[start..end].fill(0);
                Ok(())
            }
            Self::MmapReadOnly(_) => Err(Self::read_only_error()),
            Self::File(f) => {
                file_write_all_at(&f.file, start as u64, &ZERO_BLOCK)?;
                f.block_cache.invalidate(block_id);
                f.data_cache.invalidate(block_id);
                Ok(())
            }
        }
    }

    /// Zeroes `[slack_start..BLOCK_SIZE)` in `block_id` without a read-modify-write `pread`
    /// or `MetadataBlockCache` pollution, keeping `DataPageCache` coherent in place.
    #[inline]
    pub(crate) fn zero_block_tail(&mut self, block_id: u64, slack_start: usize) -> io::Result<()> {
        if slack_start >= BLOCK_SIZE {
            return Ok(());
        }
        let abs_off = block_id
            .checked_mul(BLOCK_SIZE as u64)
            .and_then(|b| b.checked_add(slack_start as u64))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "block offset overflow"))?;
        self.write_all_at(abs_off, &ZERO_BLOCK[slack_start..])
    }

    /// Copies one 4 KiB block to another 4 KiB block (used by in-place defragmentation).
    pub(crate) fn copy_block(&mut self, src_blk: u64, dst_blk: u64) -> io::Result<()> {
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::Write) {
            return Err(Self::read_only_error());
        }
        if src_blk == dst_blk {
            return Ok(());
        }
        let src_off = (src_blk as usize)
            .checked_mul(BLOCK_SIZE)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "src block overflow"))?;
        let dst_off = (dst_blk as usize)
            .checked_mul(BLOCK_SIZE)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "dst block overflow"))?;
        if src_off + BLOCK_SIZE > self.len() || dst_off + BLOCK_SIZE > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "block copy out of bounds",
            ));
        }
        match self {
            Self::Mmap(m) => {
                m.copy_within(src_off..src_off + BLOCK_SIZE, dst_off);
                Ok(())
            }
            Self::MmapReadOnly(_) => Err(Self::read_only_error()),
            Self::File(f) => {
                if let Some(arc_src) = f.block_cache.get(src_blk) {
                    file_write_all_at(&f.file, dst_off as u64, &arc_src[..])?;
                    f.block_cache.update_if_present(dst_blk, 0, &arc_src[..]);
                    f.data_cache.update_if_present(dst_blk, 0, &arc_src[..]);
                    return Ok(());
                }
                if let Some(arc_src) = f.data_cache.get_arc(src_blk) {
                    file_write_all_at(&f.file, dst_off as u64, &arc_src[..])?;
                    f.block_cache.update_if_present(dst_blk, 0, &arc_src[..]);
                    f.data_cache.update_if_present(dst_blk, 0, &arc_src[..]);
                    return Ok(());
                }
                let mut buf = [0u8; BLOCK_SIZE];
                file_read_exact_at(&f.file, src_off as u64, &mut buf)?;
                file_write_all_at(&f.file, dst_off as u64, &buf)?;
                f.block_cache.update_if_present(dst_blk, 0, &buf);
                f.data_cache.update_if_present(dst_blk, 0, &buf);
                Ok(())
            }
        }
    }

    /// Borrows a 4 KiB block for reading.
    ///
    /// - Under `Mmap`: zero-copy slice straight from the mapping.
    /// - Under `FileIo`: served from the 16-shard 4 MiB metadata block cache (populating on miss
    ///   via a single `pread`). Shard locks are always released before invoking `f`, so nested
    ///   `with_block` calls are strictly deadlock-free.
    #[inline]
    pub(crate) fn with_block<R>(&self, block_id: u64, f: impl FnOnce(&[u8]) -> R) -> io::Result<R> {
        let start = usize::try_from(block_id)
            .ok()
            .and_then(|b| b.checked_mul(BLOCK_SIZE))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "block offset overflow"))?;
        let end = start
            .checked_add(BLOCK_SIZE)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "block offset overflow"))?;
        if end > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::UnexpectedEof,
                "block read past end of image",
            ));
        }
        match self {
            Self::Mmap(m) => Ok(f(&m[start..end])),
            Self::MmapReadOnly(m) => Ok(f(&m[start..end])),
            Self::File(fb) => {
                if let Some(arc_blk) = fb.block_cache.get(block_id) {
                    return Ok(f(&arc_blk[..]));
                }
                let mut buf = [0u8; BLOCK_SIZE];
                file_read_exact_at(&fb.file, start as u64, &mut buf)?;
                let arc_blk = Arc::new(buf);
                fb.block_cache.insert(block_id, Arc::clone(&arc_blk));
                Ok(f(&arc_blk[..]))
            }
        }
    }

    /// Borrows a 4 KiB block for read-modify-write mutation.
    ///
    /// - Under `Mmap`: direct `&mut [u8]` into the mapping.
    /// - Under `FileIo`: loads from cache or `pread`, runs `f`, writes the updated block via
    ///   `pwrite`, and updates caches.
    #[inline]
    pub(crate) fn with_block_mut<R>(
        &mut self,
        block_id: u64,
        f: impl FnOnce(&mut [u8]) -> R,
    ) -> io::Result<R> {
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::Write) {
            return Err(Self::read_only_error());
        }
        let start = usize::try_from(block_id)
            .ok()
            .and_then(|b| b.checked_mul(BLOCK_SIZE))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "block offset overflow"))?;
        let end = start
            .checked_add(BLOCK_SIZE)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "block offset overflow"))?;
        if end > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "block write past end of image",
            ));
        }
        match self {
            Self::Mmap(m) => Ok(f(&mut m[start..end])),
            Self::MmapReadOnly(_) => Err(Self::read_only_error()),
            Self::File(fb) => {
                let mut buf = [0u8; BLOCK_SIZE];
                if let Some(arc_blk) = fb.block_cache.get(block_id) {
                    buf.copy_from_slice(&arc_blk[..]);
                } else {
                    file_read_exact_at(&fb.file, start as u64, &mut buf)?;
                }
                let res = f(&mut buf[..]);
                file_write_all_at(&fb.file, start as u64, &buf)?;
                fb.block_cache.insert(block_id, Arc::new(buf));
                fb.data_cache.invalidate(block_id);
                Ok(res)
            }
        }
    }

    /// Borrows a 4 KiB indirect pointer block, verifying its `OIND` CRC32C trailer when
    /// `metadata_crc()` is enabled, and passes only the valid pointer bytes (`4088` or `4096`).
    #[inline]
    pub(crate) fn with_indirect_block<R>(
        &self,
        block_id: u64,
        f: impl FnOnce(&[u8]) -> R,
    ) -> io::Result<R> {
        let verify_crc = self.metadata_crc();
        let ptr_bytes = self.ptrs_per_block() * 8;
        self.with_block(block_id, |slice| {
            if verify_crc && !crate::inode::verify_indirect_block(slice) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Indirect block {block_id} CRC32C checksum mismatch"),
                ));
            }
            Ok(f(&slice[..ptr_bytes]))
        })?
    }

    /// Borrows a 4 KiB directory block, verifying its `ODIR` CRC32C trailer when
    /// `metadata_crc()` is enabled, and passes only the valid directory entry bytes (`4088` or `4096`).
    #[inline]
    pub(crate) fn with_dir_block<R>(
        &self,
        block_id: u64,
        f: impl FnOnce(&[u8]) -> R,
    ) -> io::Result<R> {
        let verify_crc = self.metadata_crc();
        let data_limit = self.dir_block_data_limit();
        self.with_block(block_id, |slice| {
            if verify_crc && !crate::directory::verify_dir_block(slice) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Directory block {block_id} CRC32C checksum mismatch"),
                ));
            }
            Ok(f(&slice[..data_limit]))
        })?
    }

    /// Initializes an empty 4 KiB indirect pointer block (zeroing pointers and sealing `OIND`
    /// trailer when `metadata_crc()` is active).
    #[inline]
    pub(crate) fn init_indirect_block(&mut self, block_id: u64) -> io::Result<()> {
        let off = block_id
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "block offset overflow"))?;
        if self.metadata_crc() {
            let mut buf = [0u8; BLOCK_SIZE];
            crate::inode::seal_indirect_block(&mut buf);
            self.write_all_at(off, &buf)
        } else {
            self.zero_block(block_id)
        }
    }

    /// Initializes an empty 4 KiB directory block (zeroing entries and sealing `ODIR`
    /// trailer when `metadata_crc()` is active).
    #[inline]
    pub(crate) fn init_empty_dir_block(&mut self, block_id: u64) -> io::Result<()> {
        let off = block_id
            .checked_mul(BLOCK_SIZE as u64)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "block offset overflow"))?;
        if self.metadata_crc() {
            let mut buf = [0u8; BLOCK_SIZE];
            crate::directory::seal_dir_block(&mut buf);
            self.write_all_at(off, &buf)
        } else {
            self.zero_block(block_id)
        }
    }

    /// Reads an 8-byte little-endian `u64` slot from a pointer block (cached under `FileIo`),
    /// propagating any underlying I/O or CRC error.
    #[inline]
    pub(crate) fn try_read_block_ptr(&self, block_id: u64, entry_idx: usize) -> io::Result<u64> {
        if entry_idx >= self.ptrs_per_block() {
            return Ok(0);
        }
        let off = entry_idx * 8;
        let verify_crc = self.metadata_crc();
        if let Some(m) = self.as_mmap_slice() {
            let Some(blk_start) = usize::try_from(block_id)
                .ok()
                .and_then(|b| b.checked_mul(BLOCK_SIZE))
            else {
                return Ok(0);
            };
            let Some(blk_end) = blk_start.checked_add(BLOCK_SIZE) else {
                return Ok(0);
            };
            if blk_end > m.len() {
                return Ok(0);
            }
            if verify_crc && !crate::inode::verify_indirect_block(&m[blk_start..blk_end]) {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("Indirect block {block_id} CRC32C checksum mismatch"),
                ));
            }
            let start = blk_start + off;
            return Ok(u64::from_le_bytes(m[start..start + 8].try_into().unwrap()));
        }
        match self {
            Self::File(fb) => {
                if let Some(res) = fb.block_cache.read_u64_le_checked(block_id, off, verify_crc) {
                    return res.map_err(|()| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            format!("Indirect block {block_id} CRC32C checksum mismatch"),
                        )
                    });
                }
                self.with_indirect_block(block_id, |slice| {
                    u64::from_le_bytes(slice[off..off + 8].try_into().unwrap())
                })
            }
            Self::Mmap(_) | Self::MmapReadOnly(_) => unreachable!(),
        }
    }

    /// Reads an 8-byte little-endian `u64` slot from a pointer block (cached under `FileIo`).
    #[inline]
    pub(crate) fn read_block_ptr(&self, block_id: u64, entry_idx: usize) -> u64 {
        self.try_read_block_ptr(block_id, entry_idx).unwrap_or(0)
    }

    /// Writes an 8-byte little-endian `u64` slot into a pointer block, verifying & re-sealing
    /// its `OIND` CRC32C trailer when `metadata_crc()` is active.
    #[inline]
    pub(crate) fn write_block_ptr(
        &mut self,
        block_id: u64,
        entry_idx: usize,
        ptr: u64,
    ) -> io::Result<()> {
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::Write) {
            return Err(Self::read_only_error());
        }
        if entry_idx >= self.ptrs_per_block() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "pointer index out of block bounds",
            ));
        }
        let off_in_blk = entry_idx
            .checked_mul(8)
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "pointer offset overflow"))?;
        let bytes = ptr.to_le_bytes();
        if self.metadata_crc() {
            return self.with_block_mut(block_id, |slice| {
                if !crate::inode::verify_indirect_block(slice) {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("Indirect block {block_id} CRC32C checksum mismatch before write"),
                    ));
                }
                slice[off_in_blk..off_in_blk + 8].copy_from_slice(&bytes);
                crate::inode::seal_indirect_block(slice);
                Ok(())
            })?;
        }
        let blk_start = usize::try_from(block_id)
            .ok()
            .and_then(|b| b.checked_mul(BLOCK_SIZE))
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "block offset overflow"))?;
        let abs_off = blk_start + off_in_blk;
        if abs_off + 8 > self.len() {
            return Err(io::Error::new(
                io::ErrorKind::WriteZero,
                "pointer write past end of image",
            ));
        }
        match self {
            Self::Mmap(m) => {
                m[abs_off..abs_off + 8].copy_from_slice(&bytes);
                Ok(())
            }
            Self::MmapReadOnly(_) => Err(Self::read_only_error()),
            Self::File(fb) => {
                file_write_all_at(&fb.file, abs_off as u64, &bytes)?;
                fb.block_cache
                    .update_if_present(block_id, off_in_blk, &bytes);
                fb.data_cache
                    .update_if_present(block_id, off_in_blk, &bytes);
                Ok(())
            }
        }
    }

    /// Attempts to copy `[in_blk_off..in_blk_off + dst.len()]` directly from [`DataPageCache`]
    /// without blocking `pread`. Always returns `false` under `Mmap` or when the data cache is disabled.
    #[cfg_attr(
        not(all(target_os = "linux", feature = "io_uring")),
        allow(dead_code)
    )]
    #[inline]
    pub(crate) fn try_copy_data_page_into(
        &self,
        block_id: u64,
        in_blk_off: usize,
        dst: &mut [u8],
    ) -> bool {
        match self {
            Self::File(fb) if fb.data_cache.is_enabled() => {
                fb.data_cache.try_copy_into(block_id, in_blk_off, dst)
            }
            _ => false,
        }
    }

    /// Inserts a completed 4 KiB page into [`DataPageCache`] (used by `IoBackend::IoUring` refills).
    #[cfg_attr(
        not(all(target_os = "linux", feature = "io_uring")),
        allow(dead_code)
    )]
    #[inline]
    pub(crate) fn insert_data_page(&self, block_id: u64, page: Arc<[u8; BLOCK_SIZE]>) {
        if let Self::File(fb) = self {
            fb.data_cache.insert(block_id, page);
        }
    }

    /// Returns an `Arc`-pinned 4 KiB data page from [`DataPageCache`] (populating on miss via a
    /// single `pread`) under [`StorageMode::FileIo`]. Returns `Ok(None)` under `Mmap`, when
    /// caching is disabled, or if `block_id` does not cover a full `BLOCK_SIZE` aligned block.
    #[inline]
    pub(crate) fn pin_data_page(&self, block_id: u64) -> io::Result<Option<Arc<[u8; BLOCK_SIZE]>>> {
        let Self::File(fb) = self else {
            return Ok(None);
        };
        if !fb.data_cache.is_enabled() {
            return Ok(None);
        }
        let Some(start) = usize::try_from(block_id)
            .ok()
            .and_then(|b| b.checked_mul(BLOCK_SIZE))
        else {
            return Ok(None);
        };
        if start.checked_add(BLOCK_SIZE).is_none_or(|e| e > fb.len) {
            return Ok(None);
        }
        if let Some(arc) = fb.data_cache.get_arc(block_id) {
            return Ok(Some(arc));
        }
        let mut page = alloc_zeroed_arc_block();
        let page_buf = Arc::get_mut(&mut page).expect("newly allocated page Arc is unique");
        file_read_exact_at(&fb.file, start as u64, &mut page_buf[..])?;
        fb.data_cache.insert(block_id, Arc::clone(&page));
        Ok(Some(page))
    }

    #[inline]
    fn mmap_bitmap_range(
        slice_len: usize,
        start_block: u64,
        blocks: u64,
    ) -> Option<(usize, usize)> {
        let start = usize::try_from(start_block).ok()?.checked_mul(BLOCK_SIZE)?;
        let len = usize::try_from(blocks).ok()?.checked_mul(BLOCK_SIZE)?;
        let end = start.checked_add(len)?;
        (end <= slice_len).then_some((start, end))
    }

    #[inline]
    fn journal_byte_bounds(
        sb: &SuperBlock,
        total_len: usize,
    ) -> Result<(usize, usize, usize), crate::journal::JournalError> {
        let bs = sb.block_size as usize;
        let needed_u64 =
            crate::journal::JOURNAL_RESERVED_BLOCKS.saturating_mul(sb.block_size as u64);
        let too_small = || crate::journal::JournalError::RegionTooSmall {
            needed: needed_u64,
            available: total_len as u64,
        };
        let start = (sb.journal_header_block() as usize)
            .checked_mul(bs)
            .ok_or_else(too_small)?;
        let len = (crate::journal::JOURNAL_RESERVED_BLOCKS as usize)
            .checked_mul(bs)
            .ok_or_else(too_small)?;
        let end = start.checked_add(len).ok_or_else(too_small)?;
        if end > total_len {
            return Err(too_small());
        }
        Ok((start, end, len))
    }

    /// Reads the inode bitmap span as a contiguous slice (materializing on demand under lazy
    /// `FileIo` if not already loaded).
    #[inline]
    pub(crate) fn inode_bitmap_slice(&self, sb: &SuperBlock) -> Option<&[u8]> {
        debug_assert!(storage_op_permitted(
            self.is_read_only(),
            StorageOpKind::BitmapRead
        ));
        if let Some(m) = self.as_mmap_slice() {
            let (start, end) =
                Self::mmap_bitmap_range(m.len(), sb.inode_bitmap_block, sb.inode_bitmap_blocks())?;
            return Some(&m[start..end]);
        }
        match self {
            Self::File(fb) => (!fb.inode_bitmap.is_empty())
                .then(|| fb.inode_bitmap.get_or_load(&fb.file).ok())
                .flatten(),
            Self::Mmap(_) | Self::MmapReadOnly(_) => unreachable!(),
        }
    }

    /// Reads the data bitmap span as a contiguous slice (materializing on demand under lazy
    /// `FileIo` if not already loaded).
    #[inline]
    pub(crate) fn data_bitmap_slice(&self, sb: &SuperBlock) -> Option<&[u8]> {
        if let Some(m) = self.as_mmap_slice() {
            let (start, end) =
                Self::mmap_bitmap_range(m.len(), sb.data_bitmap_block, sb.data_bitmap_blocks())?;
            return Some(&m[start..end]);
        }
        match self {
            Self::File(fb) => (!fb.data_bitmap.is_empty())
                .then(|| fb.data_bitmap.get_or_load(&fb.file).ok())
                .flatten(),
            Self::Mmap(_) | Self::MmapReadOnly(_) => unreachable!(),
        }
    }

    /// Borrows the mutable inode bitmap span (auto-flushed via `pwrite` on drop under `FileIo`).
    #[inline]
    pub(crate) fn inode_bitmap_slice_mut(&mut self, sb: &SuperBlock) -> Option<BitmapSliceMut<'_>> {
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::BitmapWrite) {
            return None;
        }
        match self {
            Self::Mmap(m) => {
                let (start, end) = Self::mmap_bitmap_range(
                    m.len(),
                    sb.inode_bitmap_block,
                    sb.inode_bitmap_blocks(),
                )?;
                Some(BitmapSliceMut {
                    slice: &mut m[start..end],
                    file_writeback: None,
                    dirty_range: None,
                })
            }
            Self::MmapReadOnly(_) => None,
            Self::File(fb) => {
                if fb.inode_bitmap.is_empty() {
                    return None;
                }
                let ib_off = fb.inode_bitmap.offset();
                let slice = fb.inode_bitmap.get_mut_or_load(&fb.file).ok()?;
                Some(BitmapSliceMut {
                    slice,
                    file_writeback: Some((&fb.file, ib_off, &fb.block_cache)),
                    dirty_range: None,
                })
            }
        }
    }

    /// Borrows the mutable data bitmap span (explicitly flushed via [`BitmapSliceMut::flush_writeback`]).
    #[inline]
    pub(crate) fn data_bitmap_slice_mut(&mut self, sb: &SuperBlock) -> Option<BitmapSliceMut<'_>> {
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::BitmapWrite) {
            return None;
        }
        match self {
            Self::Mmap(m) => {
                let (start, end) = Self::mmap_bitmap_range(
                    m.len(),
                    sb.data_bitmap_block,
                    sb.data_bitmap_blocks(),
                )?;
                Some(BitmapSliceMut {
                    slice: &mut m[start..end],
                    file_writeback: None,
                    dirty_range: None,
                })
            }
            Self::MmapReadOnly(_) => None,
            Self::File(fb) => {
                if fb.data_bitmap.is_empty() {
                    return None;
                }
                let db_off = fb.data_bitmap.offset();
                let slice = fb.data_bitmap.get_mut_or_load(&fb.file).ok()?;
                Some(BitmapSliceMut {
                    slice,
                    file_writeback: Some((&fb.file, db_off, &fb.block_cache)),
                    dirty_range: None,
                })
            }
        }
    }

    /// Checks whether `inode_id` is marked allocated without materializing a lazy bitmap buffer.
    #[inline]
    pub(crate) fn is_inode_bit_set(&self, sb: &SuperBlock, inode_id: u64) -> bool {
        let Ok(bit) = usize::try_from(inode_id) else {
            return false;
        };
        if let Some(m) = self.as_mmap_slice() {
            let Some((start, end)) =
                Self::mmap_bitmap_range(m.len(), sb.inode_bitmap_block, sb.inode_bitmap_blocks())
            else {
                return false;
            };
            return crate::bitmap::BitmapRef::new(&m[start..end]).get(bit);
        }
        match self {
            Self::File(fb) => fb
                .inode_bitmap
                .is_bit_set(&fb.file, &fb.block_cache, bit)
                .unwrap_or(false),
            Self::Mmap(_) | Self::MmapReadOnly(_) => false,
        }
    }

    /// Counts allocated inodes bounded by `sb.inode_count` without materializing a lazy bitmap.
    /// Read-only `FileIo` mounts memoize the immutable count after the first scan.
    pub(crate) fn count_allocated_inodes(&self, sb: &SuperBlock) -> u64 {
        let total = usize::try_from(sb.inode_count).unwrap_or(usize::MAX);
        if let Some(m) = self.as_mmap_slice() {
            let Some((start, end)) =
                Self::mmap_bitmap_range(m.len(), sb.inode_bitmap_block, sb.inode_bitmap_blocks())
            else {
                return 0;
            };
            return crate::bitmap::BitmapRef::new(&m[start..end]).count_ones_bounded(total);
        }
        match self {
            Self::File(fb) => {
                if fb.read_only
                    && let Some(&cached) = fb.ro_allocated_inodes.get()
                {
                    return cached;
                }
                let mut rem = total;
                let mut count = 0u64;
                if fb
                    .inode_bitmap
                    .for_each_page(&fb.file, &fb.block_cache, |chunk| {
                        if rem == 0 {
                            return;
                        }
                        let take_bits = rem.min(chunk.len().saturating_mul(8));
                        count += crate::bitmap::BitmapRef::new(chunk).count_ones_bounded(take_bits);
                        rem -= take_bits;
                    })
                    .is_err()
                {
                    return 0;
                }
                if fb.read_only {
                    let _ = fb.ro_allocated_inodes.set(count);
                }
                count
            }
            Self::Mmap(_) | Self::MmapReadOnly(_) => 0,
        }
    }

    /// Streams the data bitmap as contiguous chunks (`1` slice on `Mmap`/eager `FileIo`, or
    /// `4 KiB` pages on lazy `FileIo`) without allocating a full bitmap buffer.
    pub(crate) fn for_each_data_bitmap_chunk<F>(
        &self,
        sb: &SuperBlock,
        mut f: F,
    ) -> io::Result<()>
    where
        F: FnMut(&[u8]),
    {
        if self.as_mmap_slice().is_some() {
            let slice = self
                .data_bitmap_slice(sb)
                .ok_or_else(|| io::Error::other("Bitmap not found"))?;
            f(slice);
            return Ok(());
        }
        match self {
            Self::File(fb) => {
                if fb.data_bitmap.is_empty() {
                    return Err(io::Error::other("Bitmap not found"));
                }
                fb.data_bitmap.for_each_page(&fb.file, &fb.block_cache, f)
            }
            Self::Mmap(_) | Self::MmapReadOnly(_) => unreachable!(),
        }
    }

    /// Returns total bytes currently resident in `FileIo` in-memory bitmap mirrors.
    #[inline]
    pub(crate) fn resident_bitmap_bytes(&self) -> usize {
        match self {
            Self::File(fb) => fb.inode_bitmap.resident_len() + fb.data_bitmap.resident_len(),
            Self::Mmap(_) | Self::MmapReadOnly(_) => 0,
        }
    }

    /// Borrows the mutable WAL journal region (`JOURNAL_RESERVED_BLOCKS` contiguous blocks).
    pub(crate) fn journal_region_mut(
        &mut self,
        sb: &SuperBlock,
    ) -> Result<JournalRegionMut<'_>, crate::journal::JournalError> {
        let needed_u64 =
            crate::journal::JOURNAL_RESERVED_BLOCKS.saturating_mul(sb.block_size as u64);
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::JournalWrite) {
            return Err(crate::journal::JournalError::RegionTooSmall {
                needed: needed_u64,
                available: 0,
            });
        }
        let (start, end, len) = Self::journal_byte_bounds(sb, self.len())?;
        match self {
            Self::Mmap(m) => Ok(JournalRegionMut {
                slice: &mut m[start..end],
                file_writeback: None,
                writeback: JournalWriteback::None,
            }),
            Self::MmapReadOnly(_) => Err(crate::journal::JournalError::RegionTooSmall {
                needed: needed_u64,
                available: 0,
            }),
            Self::File(fb) => {
                if fb.journal_buf.len() != len {
                    return Err(crate::journal::JournalError::RegionTooSmall {
                        needed: needed_u64,
                        available: fb.journal_buf.len() as u64,
                    });
                }
                Ok(JournalRegionMut {
                    slice: &mut fb.journal_buf,
                    file_writeback: Some((&fb.file, fb.journal_off)),
                    writeback: JournalWriteback::None,
                })
            }
        }
    }

    /// Borrows the read-only WAL journal region.
    pub(crate) fn journal_region_ref(
        &self,
        sb: &SuperBlock,
    ) -> Result<&[u8], crate::journal::JournalError> {
        debug_assert!(storage_op_permitted(
            self.is_read_only(),
            StorageOpKind::JournalRead
        ));
        let needed_u64 =
            crate::journal::JOURNAL_RESERVED_BLOCKS.saturating_mul(sb.block_size as u64);
        let (start, end, len) = Self::journal_byte_bounds(sb, self.len())?;
        match self {
            Self::Mmap(m) => Ok(&m[start..end]),
            Self::MmapReadOnly(m) => Ok(&m[start..end]),
            Self::File(fb) => {
                if fb.journal_buf.len() != len {
                    return Err(crate::journal::JournalError::RegionTooSmall {
                        needed: needed_u64,
                        available: fb.journal_buf.len() as u64,
                    });
                }
                Ok(&fb.journal_buf)
            }
        }
    }

    /// Inspects the WAL journal region strictly read-only (zero disk writes) and returns
    /// `Ok(true)` if the journal has `0` pending transactions (or the image is non-journaled),
    /// or `Ok(false)` if unrecovered pending transactions exist in the WAL ring.
    pub(crate) fn is_journal_clean_read_only(
        &self,
        sb: &SuperBlock,
    ) -> Result<bool, crate::disk::DiskManagerError> {
        if !sb.has_journal_layout() {
            return Ok(true);
        }
        let bs = sb.block_size as u64;
        match self {
            Self::Mmap(_) | Self::MmapReadOnly(_) => {
                let region = self.journal_region_ref(sb)?;
                Ok(crate::journal::pending_transactions_in_region(region, bs)? == 0)
            }
            Self::File(fb) => {
                if !fb.journal_buf.is_empty() {
                    return Ok(crate::journal::pending_transactions_in_region(
                        &fb.journal_buf,
                        bs,
                    )? == 0);
                }
                let bs_usize = sb.block_size as usize;
                let needed_u64 = crate::journal::JOURNAL_RESERVED_BLOCKS.saturating_mul(bs);
                let len = (crate::journal::JOURNAL_RESERVED_BLOCKS as usize)
                    .checked_mul(bs_usize)
                    .ok_or(crate::journal::JournalError::RegionTooSmall {
                        needed: needed_u64,
                        available: self.len() as u64,
                    })?;
                let j_off = usize::try_from(fb.journal_off).ok().ok_or(
                    crate::journal::JournalError::RegionTooSmall {
                        needed: needed_u64,
                        available: self.len() as u64,
                    },
                )?;
                let j_end = j_off.checked_add(len).ok_or(
                    crate::journal::JournalError::RegionTooSmall {
                        needed: needed_u64,
                        available: self.len() as u64,
                    },
                )?;
                if j_end > fb.len || bs_usize == 0 {
                    return Err(crate::journal::JournalError::RegionTooSmall {
                        needed: needed_u64,
                        available: fb.len as u64,
                    }
                    .into());
                }
                let mut hdr_stack = [0u8; BLOCK_SIZE];
                let mut hdr_heap = Vec::new();
                let hdr: &mut [u8] = if bs_usize <= BLOCK_SIZE {
                    &mut hdr_stack[..bs_usize]
                } else {
                    hdr_heap.resize(bs_usize, 0);
                    &mut hdr_heap
                };
                file_read_exact_at(&fb.file, fb.journal_off, hdr)?;
                let state = crate::journal::JournalState::decode(hdr)
                    .ok_or(crate::journal::JournalError::BadMagic)?;
                let ring_bytes = crate::journal::journal_ring_bytes(bs);
                if ring_bytes == 0 || (state.head % ring_bytes) == (state.tail % ring_bytes) {
                    return Ok(true);
                }
                let mut tmp = vec![0u8; len];
                tmp[..bs_usize].copy_from_slice(hdr);
                file_read_exact_at(&fb.file, fb.journal_off + bs_usize as u64, &mut tmp[bs_usize..])?;
                Ok(crate::journal::pending_transactions_in_region(&tmp, bs)? == 0)
            }
        }
    }

    /// Applies one committed [`crate::journal::MetadataOp`] directly to the backing store.
    ///
    /// - Under `Mmap`: delegates straight to [`crate::journal::apply_op_in_place`].
    /// - Under `FileIo`: updates the write-through bitmap mirrors, inode slot, or data block
    ///   slice via `pwrite` while enforcing the exact same bounds checks.
    pub(crate) fn apply_journal_op(
        &mut self,
        sb: &SuperBlock,
        op: &crate::journal::MetadataOp,
    ) -> Result<(), crate::disk::DiskManagerError> {
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::Write) {
            return Err(Self::read_only_error().into());
        }
        match self {
            Self::Mmap(m) => Ok(crate::journal::apply_op_in_place(m, sb, op)?),
            Self::MmapReadOnly(_) => Err(Self::read_only_error().into()),
            Self::File(fb) => match Self::validate_file_journal_op(
                sb,
                fb.inode_bitmap.len(),
                fb.data_bitmap.len(),
                fb.len,
                op,
            )? {
                ValidatedFileJournalOp::SetInodeBit {
                    byte_idx,
                    mask,
                    allocated,
                } => {
                    let ib_off = fb.inode_bitmap.offset();
                    let ib = fb.inode_bitmap.get_mut_or_load(&fb.file)?;
                    let new_byte = if allocated {
                        ib[byte_idx] | mask
                    } else {
                        ib[byte_idx] & !mask
                    };
                    file_write_all_at(&fb.file, ib_off + byte_idx as u64, &[new_byte])?;
                    ib[byte_idx] = new_byte;
                    sync_block_cache_range(
                        &fb.block_cache,
                        ib_off + byte_idx as u64,
                        &ib[byte_idx..byte_idx + 1],
                    );
                    Ok(())
                }
                ValidatedFileJournalOp::SetDataBit {
                    byte_idx,
                    mask,
                    allocated,
                } => {
                    let db_off = fb.data_bitmap.offset();
                    let db = fb.data_bitmap.get_mut_or_load(&fb.file)?;
                    let new_byte = if allocated {
                        db[byte_idx] | mask
                    } else {
                        db[byte_idx] & !mask
                    };
                    file_write_all_at(&fb.file, db_off + byte_idx as u64, &[new_byte])?;
                    db[byte_idx] = new_byte;
                    sync_block_cache_range(
                        &fb.block_cache,
                        db_off + byte_idx as u64,
                        &db[byte_idx..byte_idx + 1],
                    );
                    Ok(())
                }
                ValidatedFileJournalOp::SetDataBitRange {
                    start_bit,
                    count,
                    allocated,
                } => {
                    if count == 0 {
                        return Ok(());
                    }
                    let byte_start = start_bit / 8;
                    let byte_end = (start_bit + count).div_ceil(8);
                    let db_off = fb.data_bitmap.offset();
                    let db = fb.data_bitmap.get_mut_or_load(&fb.file)?;
                    let prev = db[byte_start..byte_end].to_vec();
                    {
                        let mut bm = crate::bitmap::Bitmap::new(db);
                        if allocated {
                            bm.set_range(start_bit, count);
                        } else {
                            bm.clear_range(start_bit, count);
                        }
                    }
                    if let Err(e) = file_write_all_at(
                        &fb.file,
                        db_off + byte_start as u64,
                        &db[byte_start..byte_end],
                    ) {
                        db[byte_start..byte_end].copy_from_slice(&prev);
                        return Err(e.into());
                    }
                    sync_block_cache_range(
                        &fb.block_cache,
                        db_off + byte_start as u64,
                        &db[byte_start..byte_end],
                    );
                    Ok(())
                }
                ValidatedFileJournalOp::WriteInode { abs_off, data } => {
                    file_write_all_at(&fb.file, abs_off as u64, data)?;
                    fb.sync_mirrors_on_write(abs_off as u64, data);
                    Ok(())
                }
                ValidatedFileJournalOp::WriteBlockSlice {
                    abs_off,
                    block_id,
                    slice_off,
                    data,
                } => {
                    file_write_all_at(&fb.file, abs_off as u64, data)?;
                    fb.block_cache.update_if_present(block_id, slice_off, data);
                    fb.data_cache.update_if_present(block_id, slice_off, data);
                    Ok(())
                }
            },
        }
    }

    fn validate_file_journal_op<'a>(
        sb: &SuperBlock,
        inode_bitmap_len: usize,
        data_bitmap_len: usize,
        file_len: usize,
        op: &'a crate::journal::MetadataOp,
    ) -> Result<ValidatedFileJournalOp<'a>, crate::journal::JournalError> {
        use crate::journal::{JournalError, MetadataOp};
        let bs = sb.block_size as u64;
        match op {
            MetadataOp::SetInodeBitmap {
                inode_id,
                allocated,
            } => {
                let err = || JournalError::BlockOutOfRange {
                    block_id: *inode_id,
                };
                if *inode_id >= sb.usable_inode_count() {
                    return Err(err());
                }
                let bit = usize::try_from(*inode_id).map_err(|_| err())?;
                let byte_idx = bit / 8;
                if byte_idx >= inode_bitmap_len {
                    return Err(err());
                }
                Ok(ValidatedFileJournalOp::SetInodeBit {
                    byte_idx,
                    mask: 1u8 << (bit % 8),
                    allocated: *allocated,
                })
            }
            MetadataOp::SetDataBitmap {
                block_id,
                allocated,
            } => {
                let err = || JournalError::BlockOutOfRange {
                    block_id: *block_id,
                };
                if *block_id < sb.data_block_start || *block_id >= sb.block_count {
                    return Err(err());
                }
                let bit = block_id.saturating_sub(sb.data_block_start);
                let byte_idx = (bit / 8) as usize;
                if byte_idx >= data_bitmap_len {
                    return Err(err());
                }
                Ok(ValidatedFileJournalOp::SetDataBit {
                    byte_idx,
                    mask: 1u8 << (bit % 8),
                    allocated: *allocated,
                })
            }
            MetadataOp::SetDataBitmapRange {
                start_block,
                count,
                allocated,
            } => {
                let err = || JournalError::BlockOutOfRange {
                    block_id: *start_block,
                };
                let end_block = start_block.checked_add(*count as u64).ok_or_else(err)?;
                if *start_block < sb.data_block_start || end_block > sb.block_count {
                    return Err(err());
                }
                let start_bit = usize::try_from(start_block.saturating_sub(sb.data_block_start))
                    .map_err(|_| err())?;
                let count_usize = usize::try_from(*count).map_err(|_| err())?;
                let end_bit = start_bit.checked_add(count_usize).ok_or_else(err)?;
                if end_bit > data_bitmap_len.saturating_mul(8) {
                    return Err(err());
                }
                Ok(ValidatedFileJournalOp::SetDataBitRange {
                    start_bit,
                    count: count_usize,
                    allocated: *allocated,
                })
            }
            MetadataOp::WriteInode {
                inode_id,
                inode_bytes,
            } => {
                let err = || JournalError::BlockOutOfRange {
                    block_id: *inode_id,
                };
                if *inode_id >= sb.usable_inode_count() {
                    return Err(err());
                }
                let table_start = sb.inode_table_block.checked_mul(bs).ok_or(
                    JournalError::BlockOutOfRange {
                        block_id: sb.inode_table_block,
                    },
                )?;
                let rel = inode_id
                    .checked_mul(crate::inode_format::INODE_SLOT_SIZE as u64)
                    .ok_or_else(err)?;
                let abs_off = table_start
                    .checked_add(rel)
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or_else(err)?;
                let end = abs_off
                    .checked_add(crate::inode_format::INODE_SLOT_SIZE)
                    .ok_or_else(err)?;
                if end > file_len {
                    return Err(err());
                }
                Ok(ValidatedFileJournalOp::WriteInode {
                    abs_off,
                    data: &inode_bytes[..],
                })
            }
            MetadataOp::WriteBlockSlice {
                block_id,
                offset,
                data,
            } => {
                let err = || JournalError::BlockOutOfRange {
                    block_id: *block_id,
                };
                if *block_id < sb.data_block_start || *block_id >= sb.block_count {
                    return Err(err());
                }
                let slice_off = usize::try_from(*offset).map_err(|_| err())?;
                let slice_end = slice_off.checked_add(data.len()).ok_or_else(err)?;
                if slice_end > bs as usize {
                    return Err(err());
                }
                let blk_start = block_id
                    .checked_mul(bs)
                    .and_then(|v| usize::try_from(v).ok())
                    .ok_or_else(err)?;
                let abs_off = blk_start.checked_add(slice_off).ok_or_else(err)?;
                let abs_end = abs_off.checked_add(data.len()).ok_or_else(err)?;
                if abs_end > file_len {
                    return Err(err());
                }
                Ok(ValidatedFileJournalOp::WriteBlockSlice {
                    abs_off,
                    block_id: *block_id,
                    slice_off,
                    data: data.as_slice(),
                })
            }
        }
    }

    fn flush_dirty_bitmap_spans(
        file: &File,
        block_cache: &MetadataBlockCache,
        base_off: u64,
        bitmap_buf: &mut [u8],
        spans: &mut Vec<(usize, usize)>,
        merge_gap: usize,
    ) -> io::Result<()> {
        Self::coalesce_dirty_byte_spans(spans, merge_gap);
        for &(s, e) in spans.iter() {
            if let Err(err) = file_write_all_at(file, base_off + s as u64, &bitmap_buf[s..e]) {
                for &(rs, re) in spans.iter() {
                    let _ = file_read_exact_at(file, base_off + rs as u64, &mut bitmap_buf[rs..re]);
                }
                return Err(err);
            }
            sync_block_cache_range(block_cache, base_off + s as u64, &bitmap_buf[s..e]);
        }
        Ok(())
    }

    /// Merges sorted non-empty half-open byte intervals `[start, end)` in place whenever
    /// adjacent intervals overlap or are separated by at most `max_gap` bytes, returning
    /// the new compacted slice length.
    #[inline]
    pub(crate) fn merge_sorted_nonempty_spans(spans: &mut [(usize, usize)], max_gap: usize) -> usize {
        if spans.len() <= 1 {
            return spans.len();
        }
        let mut write_idx = 0usize;
        for i in 1..spans.len() {
            let (ns, ne) = spans[i];
            let cur_end = spans[write_idx].1;
            if ns <= cur_end.saturating_add(max_gap) {
                spans[write_idx].1 = cur_end.max(ne);
            } else {
                write_idx += 1;
                spans[write_idx] = (ns, ne);
            }
        }
        write_idx + 1
    }

    /// Coalesces half-open byte intervals `[start, end)` in place, merging intervals that
    /// overlap or are separated by at most `max_gap` bytes.
    pub(crate) fn coalesce_dirty_byte_spans(spans: &mut Vec<(usize, usize)>, max_gap: usize) {
        spans.retain(|&(s, e)| s < e);
        if spans.len() <= 1 {
            return;
        }
        spans.sort_unstable_by_key(|&(s, e)| (s, e));
        let new_len = Self::merge_sorted_nonempty_spans(spans, max_gap);
        spans.truncate(new_len);
    }

    /// Applies a slice of committed [`crate::journal::MetadataOp`] records directly to the
    /// backing store, coalescing adjacent bitmap and metadata writes under [`StorageMode::FileIo`].
    pub(crate) fn apply_journal_ops(
        &mut self,
        sb: &SuperBlock,
        ops: &[crate::journal::MetadataOp],
    ) -> Result<(), crate::disk::DiskManagerError> {
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::Write) {
            return Err(Self::read_only_error().into());
        }
        match self {
            Self::Mmap(m) => {
                for op in ops {
                    crate::journal::apply_op_in_place(m, sb, op)?;
                }
                Ok(())
            }
            Self::MmapReadOnly(_) => Err(Self::read_only_error().into()),
            Self::File(_) if ops.is_empty() => Ok(()),
            Self::File(_) if ops.len() == 1 => self.apply_journal_op(sb, &ops[0]),
            Self::File(fb) => {
                const BITMAP_MERGE_GAP_BYTES: usize = 64;
                let mut has_inode_bitmap_ops = false;
                let mut has_data_bitmap_ops = false;
                let mut inode_bitmap_ops: Vec<(usize, u8, bool)> = Vec::new();
                let mut data_bitmap_ops: Vec<ValidatedFileJournalOp<'_>> = Vec::new();
                let mut payload_writes: Vec<(usize, usize, &[u8])> = Vec::new();

                // 1. Validate every op upfront before mutating any mirror or issuing I/O.
                let ib_len = fb.inode_bitmap.len();
                let db_len = fb.data_bitmap.len();
                for (order, op) in ops.iter().enumerate() {
                    match Self::validate_file_journal_op(sb, ib_len, db_len, fb.len, op)? {
                        ValidatedFileJournalOp::SetInodeBit {
                            byte_idx,
                            mask,
                            allocated,
                        } => {
                            has_inode_bitmap_ops = true;
                            inode_bitmap_ops.push((byte_idx, mask, allocated));
                        }
                        v @ (ValidatedFileJournalOp::SetDataBit { .. }
                        | ValidatedFileJournalOp::SetDataBitRange { .. }) => {
                            if !matches!(v, ValidatedFileJournalOp::SetDataBitRange { count: 0, .. })
                            {
                                has_data_bitmap_ops = true;
                                data_bitmap_ops.push(v);
                            }
                        }
                        ValidatedFileJournalOp::WriteInode { abs_off, data }
                        | ValidatedFileJournalOp::WriteBlockSlice { abs_off, data, .. } => {
                            if !data.is_empty() {
                                payload_writes.push((abs_off, order, data));
                            }
                        }
                    }
                }

                // 2. Apply and coalesce inode bitmap updates.
                if has_inode_bitmap_ops {
                    let ib_off = fb.inode_bitmap.offset();
                    let ib = fb.inode_bitmap.get_mut_or_load(&fb.file)?;
                    let mut spans = Vec::with_capacity(inode_bitmap_ops.len());
                    for (byte_idx, mask, allocated) in inode_bitmap_ops {
                        if allocated {
                            ib[byte_idx] |= mask;
                        } else {
                            ib[byte_idx] &= !mask;
                        }
                        spans.push((byte_idx, byte_idx + 1));
                    }
                    Self::flush_dirty_bitmap_spans(
                        &fb.file,
                        &fb.block_cache,
                        ib_off,
                        ib,
                        &mut spans,
                        BITMAP_MERGE_GAP_BYTES,
                    )?;
                }

                // 3. Apply and coalesce data bitmap updates.
                if has_data_bitmap_ops {
                    let db_off = fb.data_bitmap.offset();
                    let db = fb.data_bitmap.get_mut_or_load(&fb.file)?;
                    let mut spans = Vec::with_capacity(data_bitmap_ops.len());
                    for op in data_bitmap_ops {
                        match op {
                            ValidatedFileJournalOp::SetDataBit {
                                byte_idx,
                                mask,
                                allocated,
                            } => {
                                if allocated {
                                    db[byte_idx] |= mask;
                                } else {
                                    db[byte_idx] &= !mask;
                                }
                                spans.push((byte_idx, byte_idx + 1));
                            }
                            ValidatedFileJournalOp::SetDataBitRange {
                                start_bit,
                                count,
                                allocated,
                            } => {
                                {
                                    let mut bm = crate::bitmap::Bitmap::new(db);
                                    if allocated {
                                        bm.set_range(start_bit, count);
                                    } else {
                                        bm.clear_range(start_bit, count);
                                    }
                                }
                                spans.push((start_bit / 8, (start_bit + count).div_ceil(8)));
                            }
                            _ => unreachable!(),
                        }
                    }
                    Self::flush_dirty_bitmap_spans(
                        &fb.file,
                        &fb.block_cache,
                        db_off,
                        db,
                        &mut spans,
                        BITMAP_MERGE_GAP_BYTES,
                    )?;
                }

                // 4. Coalesce adjacent/overlapping WriteInode and WriteBlockSlice writes while
                //    strictly preserving original op order for any overlapping byte ranges.
                if !payload_writes.is_empty() {
                    payload_writes.sort_unstable_by_key(|&(abs_off, order, _)| (abs_off, order));
                    let mut idx = 0usize;
                    while idx < payload_writes.len() {
                        let run_start = payload_writes[idx].0;
                        let mut run_end = run_start + payload_writes[idx].2.len();
                        let mut end_idx = idx + 1;
                        while end_idx < payload_writes.len() && payload_writes[end_idx].0 <= run_end
                        {
                            run_end = run_end
                                .max(payload_writes[end_idx].0 + payload_writes[end_idx].2.len());
                            end_idx += 1;
                        }
                        if end_idx == idx + 1 {
                            let slice = payload_writes[idx].2;
                            file_write_all_at(&fb.file, run_start as u64, slice)?;
                            fb.sync_mirrors_on_write(run_start as u64, slice);
                        } else {
                            let mut comp = payload_writes[idx..end_idx].to_vec();
                            comp.sort_unstable_by_key(|&(_, order, _)| order);
                            let mut buf = vec![0u8; run_end - run_start];
                            for &(off, _, data) in &comp {
                                let rel = off - run_start;
                                buf[rel..rel + data.len()].copy_from_slice(data);
                            }
                            file_write_all_at(&fb.file, run_start as u64, &buf)?;
                            fb.sync_mirrors_on_write(run_start as u64, &buf);
                        }
                        idx = end_idx;
                    }
                }

                Ok(())
            }
        }
    }

    /// Returns `(metadata_block_cache, data_page_cache)` hit/miss/eviction metrics.
    #[inline]
    pub(crate) fn cache_metrics_snapshot(
        &self,
    ) -> (crate::metrics::CacheMetrics, crate::metrics::CacheMetrics) {
        match self {
            Self::File(fb) => (
                fb.block_cache.metrics_snapshot(),
                fb.data_cache.metrics_snapshot(),
            ),
            Self::Mmap(_) | Self::MmapReadOnly(_) => Default::default(),
        }
    }

    /// Resets `MetadataBlockCache` and `DataPageCache` hit/miss/eviction counters.
    #[inline]
    pub(crate) fn reset_cache_metrics(&self) {
        if let Self::File(fb) = self {
            fb.block_cache.reset_metrics();
            fb.data_cache.reset_metrics();
        }
    }

    /// Synchronously flushes the entire image to persistent storage.
    #[inline]
    pub(crate) fn flush(&self) -> io::Result<()> {
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::Flush) {
            return Ok(());
        }
        #[cfg(test)]
        record_storage_trace(StorageTraceEvent::Flush);
        match self {
            Self::Mmap(m) => {
                let t0 = m.metrics.as_ref().and_then(|mt| mt.start_timer());
                let res = crate::retry_eintr(|| m.mmap.flush());
                if let Some(mt) = &m.metrics {
                    mt.record_storage_sync(t0);
                }
                res
            }
            Self::MmapReadOnly(_) => Ok(()),
            Self::File(f) => {
                crash_sim::check_sync_fault(&f.file)?;
                let t0 = f.metrics.as_ref().and_then(|mt| mt.start_timer());
                crate::retry_eintr(|| f.file.sync_data())?;
                if let Some(mt) = &f.metrics {
                    mt.record_storage_sync(t0);
                }
                f.synced_len.store(f.len as u64, Ordering::Release);
                f.needs_full_sync.store(false, Ordering::Release);
                crash_sim::record_sync(&f.file);
                Ok(())
            }
        }
    }

    /// Asynchronously schedules dirty pages for writeback.
    #[inline]
    pub(crate) fn flush_async(&self) -> io::Result<()> {
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::Flush) {
            return Ok(());
        }
        match self {
            Self::Mmap(m) => crate::retry_eintr(|| m.flush_async()),
            Self::MmapReadOnly(_) | Self::File(_) => Ok(()),
        }
    }

    /// Re-maps `Mmap` or updates cached byte length for `FileIo` after growing the underlying
    /// image file to `new_len` bytes in place.
    pub(crate) fn remap_after_grow(&mut self, file: &File, new_len: u64) -> io::Result<()> {
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::Write) {
            return Err(Self::read_only_error());
        }
        let new_usize = usize::try_from(new_len).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "image size overflows usize")
        })?;
        let metrics = self.metrics_clone();
        let metadata_crc = self.metadata_crc();
        match self {
            Self::Mmap(_) => {
                // SAFETY: caller holds exclusive write lock and extended `file` to `new_len`.
                let mmap = unsafe { MmapOptions::new().map_mut(file)? };
                let mut tm = TrackedMmap::new(mmap, metrics);
                tm.metadata_crc = metadata_crc;
                *self = Self::Mmap(tm);
                Ok(())
            }
            Self::MmapReadOnly(_) => Err(Self::read_only_error()),
            Self::File(fb) => {
                fb.len = new_usize;
                fb.needs_full_sync.store(true, Ordering::Release);
                Ok(())
            }
        }
    }

    /// Truncates the underlying image file to `new_len` bytes and remaps `Mmap` (or invalidates
    /// truncated tail caches and updates `fb.len` under `FileIo`).
    ///
    /// On `Mmap`, drops the old mapping BEFORE `file.set_len(new_len)` so virtual memory never
    /// retains out-of-range mapped pages during OS truncation.
    pub(crate) fn truncate_and_remap(
        &mut self,
        file: &File,
        new_len: u64,
        sb: &SuperBlock,
    ) -> io::Result<()> {
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::Write) {
            return Err(Self::read_only_error());
        }
        let new_usize = usize::try_from(new_len).map_err(|_| {
            io::Error::new(io::ErrorKind::InvalidInput, "image size overflows usize")
        })?;
        let prev_metrics = self.metrics_clone();
        let prev_metadata_crc = self.metadata_crc();
        match self {
            Self::Mmap(m) => {
                let old_len = m.len();
                let cloned = file.try_clone()?;
                let mut placeholder = Box::new(FileBacking::new(cloned, old_len));
                placeholder.metrics = prev_metrics.clone();
                placeholder.metadata_crc = prev_metadata_crc;
                *self = Self::File(placeholder);
                let step = || -> io::Result<MmapMut> {
                    crash_sim::check_set_len_fault(file, new_len)?;
                    file.set_len(new_len)?;
                    crash_sim::record_set_len(file, new_len);
                    crash_sim::check_sync_fault(file)?;
                    let t0 = prev_metrics.as_ref().and_then(|mt| mt.start_timer());
                    file.sync_data()?;
                    if let Some(mt) = &prev_metrics {
                        mt.record_storage_sync(t0);
                    }
                    crash_sim::record_sync(file);
                    // SAFETY: caller holds exclusive write lock on `file` and resized to `new_len`.
                    unsafe { MmapOptions::new().map_mut(file) }
                };
                match step() {
                    Ok(mmap) => {
                        let mut tm = TrackedMmap::new(mmap, prev_metrics);
                        tm.metadata_crc = prev_metadata_crc;
                        *self = Self::Mmap(tm);
                        Ok(())
                    }
                    Err(e) => {
                        // Attempt to restore `Mmap` over whatever valid length `file` currently has.
                        // SAFETY: caller holds exclusive write lock on `file`.
                        if let Ok(restored) = unsafe { MmapOptions::new().map_mut(file) } {
                            let mut tm = TrackedMmap::new(restored, prev_metrics);
                            tm.metadata_crc = prev_metadata_crc;
                            *self = Self::Mmap(tm);
                        } else if let Self::File(fb) = self {
                            fb.len = file
                                .metadata()
                                .ok()
                                .and_then(|meta| usize::try_from(meta.len()).ok())
                                .unwrap_or(old_len);
                            let _ = fb.configure_regions(sb);
                        }
                        Err(e)
                    }
                }
            }
            Self::MmapReadOnly(_) => Err(Self::read_only_error()),
            Self::File(fb) => {
                let old_blocks = (fb.len / BLOCK_SIZE) as u64;
                let new_blocks = new_len / BLOCK_SIZE as u64;
                if old_blocks > new_blocks {
                    fb.block_cache
                        .invalidate_block_range(new_blocks, old_blocks.saturating_sub(1));
                    fb.data_cache
                        .invalidate_block_range(new_blocks, old_blocks.saturating_sub(1));
                }
                crash_sim::check_set_len_fault(file, new_len)?;
                file.set_len(new_len)?;
                fb.len = new_usize;
                crash_sim::record_set_len(file, new_len);
                crash_sim::check_sync_fault(file)?;
                let t0 = fb.metrics.as_ref().and_then(|mt| mt.start_timer());
                file.sync_data()?;
                if let Some(mt) = &fb.metrics {
                    mt.record_storage_sync(t0);
                }
                fb.synced_len.store(new_len, Ordering::Release);
                fb.needs_full_sync.store(false, Ordering::Release);
                crash_sim::record_sync(file);
                Ok(())
            }
        }
    }

    /// Synchronously flushes a byte range `[offset..offset + len]`.
    #[inline]
    pub(crate) fn flush_range(&self, offset: usize, len: usize) -> io::Result<()> {
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::Flush) {
            return Ok(());
        }
        #[cfg(test)]
        record_storage_trace(StorageTraceEvent::FlushRange { offset, len });
        match self {
            Self::Mmap(m) => {
                let t0 = m.metrics.as_ref().and_then(|mt| mt.start_timer());
                let res = crate::retry_eintr(|| m.mmap.flush_range(offset, len));
                if let Some(mt) = &m.metrics {
                    mt.record_storage_sync(t0);
                }
                res
            }
            Self::MmapReadOnly(_) => Ok(()),
            Self::File(f) => {
                let strategy = select_file_io_range_sync(
                    cfg!(target_os = "linux"),
                    f.read_only,
                    f.needs_full_sync.load(Ordering::Acquire),
                    f.len as u64,
                    f.synced_len.load(Ordering::Acquire),
                    offset as u64,
                    len as u64,
                );
                match strategy {
                    FileIoRangeSyncStrategy::Noop => Ok(()),
                    FileIoRangeSyncStrategy::FullSyncData => {
                        crash_sim::check_sync_fault(&f.file)?;
                        let t0 = f.metrics.as_ref().and_then(|mt| mt.start_timer());
                        crate::retry_eintr(|| f.file.sync_data())?;
                        if let Some(mt) = &f.metrics {
                            mt.record_storage_sync(t0);
                        }
                        f.synced_len.store(f.len as u64, Ordering::Release);
                        f.needs_full_sync.store(false, Ordering::Release);
                        crash_sim::record_sync(&f.file);
                        Ok(())
                    }
                }
            }
        }
    }

    /// Asynchronously schedules a byte range `[offset..offset + len]` for writeback.
    #[inline]
    pub(crate) fn flush_async_range(&self, offset: usize, len: usize) -> io::Result<()> {
        if !storage_op_permitted(self.is_read_only(), StorageOpKind::Flush) {
            return Ok(());
        }
        match self {
            Self::Mmap(m) => crate::retry_eintr(|| m.flush_async_range(offset, len)),
            Self::MmapReadOnly(_) | Self::File(_) => Ok(()),
        }
    }

    /// Invalidates cached user-space data/metadata pages covering blocks
    /// `[start_block..start_block + count)`. Used after external FD-level writes
    /// (`FICLONERANGE`, `copy_file_range`, raw `pwrite`) bypass `ImageBacking`.
    pub(crate) fn invalidate_block_range_caches(&self, start_block: u64, count: u64) {
        if count == 0 {
            return;
        }
        if let Self::File(f) = self {
            let last_block = start_block.saturating_add(count - 1);
            f.data_cache.invalidate_block_range(start_block, last_block);
            f.block_cache
                .invalidate_block_range(start_block, last_block);
        }
    }

    #[cfg(test)]
    pub(crate) fn replace_file_for_test(&mut self, file: File) {
        if let Self::File(fb) = self {
            fb.file = file;
        }
    }

    #[cfg(test)]
    pub(crate) fn journal_buf_len_for_test(&self) -> usize {
        match self {
            Self::File(fb) => fb.journal_buf.len(),
            Self::Mmap(_) | Self::MmapReadOnly(_) => 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn set_lazy_bitmap_threshold_for_test(&mut self, bytes: usize) {
        if let Self::File(fb) = self {
            fb.lazy_bitmap_threshold_bytes = bytes;
        }
    }

    #[cfg(test)]
    pub(crate) fn metadata_cache_contains_for_test(&self, block_id: u64) -> bool {
        match self {
            Self::File(fb) => fb.block_cache.shards[MetadataBlockCache::shard_idx(block_id)]
                .read()
                .unwrap_or_else(|e| e.into_inner())
                .map
                .contains_key(&block_id),
            Self::Mmap(_) | Self::MmapReadOnly(_) => false,
        }
    }
}

#[cfg(test)]
mod read_only_backing_tests {
    use super::*;
    use std::fs::OpenOptions;

    #[test]
    fn read_only_backing_rejects_all_low_level_mutations() {
        for mode in [StorageMode::Mmap, StorageMode::FileIo] {
            let path = std::env::temp_dir().join(format!(
                "oifs_ro_backing_{:?}_{}.img",
                mode,
                std::process::id()
            ));
            let _ = std::fs::remove_file(&path);

            let total_size = 2 * 1024 * 1024u64;
            let sb = SuperBlock::new_journaled(total_size / BLOCK_SIZE as u64);
            {
                let f = OpenOptions::new()
                    .read(true)
                    .write(true)
                    .create(true)
                    .truncate(true)
                    .open(&path)
                    .unwrap();
                f.set_len(total_size).unwrap();
                let mut rw = ImageBacking::open(&f, StorageMode::Mmap).unwrap();
                let bytes = bincode::serialize(&sb).unwrap();
                rw.write_all_at(0, &bytes).unwrap();
                {
                    let mut reg = rw.journal_region_mut(&sb).unwrap();
                    crate::journal::JournalRing::create(&mut reg, sb.block_size as u64).unwrap();
                    reg.mark_full();
                    reg.flush_writeback().unwrap();
                }
                rw.flush().unwrap();
            }

            let ro_file = OpenOptions::new().read(true).open(&path).unwrap();
            let mut ro = ImageBacking::open_read_only(&ro_file, mode).unwrap();
            assert!(ro.is_read_only());
            assert_eq!(ro.mode(), mode);
            assert_eq!(ro.as_mmap_slice().is_some(), mode == StorageMode::Mmap);
            ro.configure_regions(&sb).unwrap();
            assert_eq!(ro.journal_buf_len_for_test(), 0);
            assert!(ro.is_journal_clean_read_only(&sb).unwrap());

            assert_eq!(
                ro.write_all_at(0, &[1, 2, 3]).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert_eq!(
                ro.write_block_ptr(sb.data_block_start, 0, 123)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
            assert_eq!(
                ro.zero_block(sb.data_block_start).unwrap_err().kind(),
                io::ErrorKind::PermissionDenied
            );
            assert_eq!(
                ro.copy_block(sb.data_block_start, sb.data_block_start + 1)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
            assert_eq!(
                ro.with_block_mut(sb.data_block_start, |b| b[0] = 9)
                    .unwrap_err()
                    .kind(),
                io::ErrorKind::PermissionDenied
            );
            assert!(ro.inode_bitmap_slice_mut(&sb).is_none());
            assert!(ro.data_bitmap_slice_mut(&sb).is_none());
            assert!(ro.journal_region_mut(&sb).is_err());
            let op = crate::journal::MetadataOp::SetInodeBitmap {
                inode_id: 1,
                allocated: true,
            };
            assert!(ro.apply_journal_op(&sb, &op).is_err());
            assert!(ro.flush().is_ok());
            assert!(ro.flush_async().is_ok());
            assert!(ro.flush_range(0, BLOCK_SIZE).is_ok());
            assert!(ro.flush_async_range(0, BLOCK_SIZE).is_ok());

            let _ = std::fs::remove_file(&path);
        }
    }

    #[test]
    fn metadata_block_cache_second_chance_clock_retains_hot_block() {
        let cache = MetadataBlockCache::new();
        // Collect 70 block IDs that hash to shard 0 so inserting all of them triggers eviction
        // beyond `MAX_PER_SHARD == 64`.
        let mut shard0_blocks = Vec::with_capacity(70);
        let mut candidate = 1u64;
        while shard0_blocks.len() < 70 {
            if MetadataBlockCache::shard_idx(candidate) == 0 {
                shard0_blocks.push(candidate);
            }
            candidate += 1;
        }

        let hot_id = shard0_blocks[0];
        let mut hot_page = [0u8; BLOCK_SIZE];
        hot_page[..8].copy_from_slice(&0xDEAD_BEEF_CAFE_BABEu64.to_le_bytes());
        cache.insert(hot_id, Arc::new(hot_page));

        for (i, &blk) in shard0_blocks.iter().enumerate().skip(1) {
            // Re-access `hot_id` periodically so its Second-Chance reference bit is refreshed
            // before subsequent evictions reach it.
            if i % 8 == 0 {
                assert_eq!(
                    cache.read_u64_le(hot_id, 0),
                    Some(0xDEAD_BEEF_CAFE_BABE),
                    "hot block should stay cached at step {i}"
                );
            }
            cache.insert(blk, Arc::new([i as u8; BLOCK_SIZE]));
        }

        assert!(
            cache.get(hot_id).is_some(),
            "Second-Chance Clock must retain repeatedly referenced hot block"
        );
        assert_eq!(cache.count.load(Ordering::Acquire), MetadataBlockCache::MAX_PER_SHARD);
    }

    #[test]
    fn file_io_read_data_cached_multi_block_preadv_and_copy_block_cache_coherence() {
        let path = std::env::temp_dir().join(format!(
            "oifs_file_io_preadv_copy_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let total_size = 512 * 1024u64;
        let sb = SuperBlock::new(total_size / BLOCK_SIZE as u64);
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        f.set_len(total_size).unwrap();
        let mut backing = ImageBacking::open(&f, StorageMode::FileIo).unwrap();
        let sb_bytes = bincode::serialize(&sb).unwrap();
        backing.write_all_at(0, &sb_bytes).unwrap();
        backing.configure_regions(&sb).unwrap();

        let base = sb.data_block_start;
        let mut payload = vec![0u8; 16 * BLOCK_SIZE];
        for (i, b) in payload.iter_mut().enumerate() {
            *b = ((i * 29 + i / 257) & 0xFF) as u8;
        }
        backing
            .write_all_at(base * BLOCK_SIZE as u64, &payload)
            .unwrap();

        // 1. Multi-block unaligned miss across 11 blocks -> exercises `preadv` scatter-gather.
        let unaligned_off = base * BLOCK_SIZE as u64 + 777;
        let mut dst = vec![0u8; 10 * BLOCK_SIZE + 555];
        backing.read_data_cached(unaligned_off, &mut dst).unwrap();
        assert_eq!(dst, payload[777..777 + dst.len()]);

        // Every spanned block is now populated in `DataPageCache`.
        let mut cached_only = vec![0u8; dst.len()];
        assert!(backing
            .try_read_data_cached_only(unaligned_off, &mut cached_only)
            .is_some());
        assert_eq!(cached_only, dst);

        // 2. `copy_block` when `src` is in `MetadataBlockCache` and `dst` is already cached.
        let meta_src = base;
        let meta_dst = base + 1;
        backing.with_block(meta_src, |_| {}).unwrap();
        backing.with_block(meta_dst, |_| {}).unwrap();
        backing
            .read_data_cached(meta_dst * BLOCK_SIZE as u64, &mut [0u8; 64])
            .unwrap();
        backing.copy_block(meta_src, meta_dst).unwrap();

        let mut disk_dst = [0u8; BLOCK_SIZE];
        backing
            .read_exact_at(meta_dst * BLOCK_SIZE as u64, &mut disk_dst)
            .unwrap();
        backing
            .with_block(meta_dst, |cached| assert_eq!(cached, &disk_dst[..]))
            .unwrap();
        let mut data_dst = [0u8; BLOCK_SIZE];
        assert!(backing
            .try_read_data_cached_only(meta_dst * BLOCK_SIZE as u64, &mut data_dst)
            .is_some());
        assert_eq!(data_dst, disk_dst);

        // 3. `copy_block` when `src` is only in `DataPageCache`.
        let data_src = base + 2;
        let data_dst_blk = base + 3;
        backing.copy_block(data_src, data_dst_blk).unwrap();
        backing
            .read_exact_at(data_dst_blk * BLOCK_SIZE as u64, &mut disk_dst)
            .unwrap();
        assert_eq!(
            &disk_dst[..],
            &payload[2 * BLOCK_SIZE..3 * BLOCK_SIZE]
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn file_io_apply_journal_ops_coalescing_overlap_and_error_rollback() {
        use crate::journal::MetadataOp;

        let path = std::env::temp_dir().join(format!(
            "oifs_file_io_apply_ops_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let total_size = 512 * 1024u64;
        let sb = SuperBlock::new_journaled(total_size / BLOCK_SIZE as u64);
        {
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.set_len(total_size).unwrap();
            let mut backing = ImageBacking::open(&f, StorageMode::FileIo).unwrap();
            let sb_bytes = bincode::serialize(&sb).unwrap();
            backing.write_all_at(0, &sb_bytes).unwrap();
            backing.configure_regions(&sb).unwrap();

            // Prime `MetadataBlockCache` on the bitmap blocks to test cache coherence.
            backing.with_block(sb.inode_bitmap_block, |_| {}).unwrap();
            backing.with_block(sb.data_bitmap_block, |_| {}).unwrap();

            let blk = sb.data_block_start;
            let mut inode0 = [0u8; crate::inode_format::INODE_SLOT_SIZE];
            inode0.fill(0x11);
            let mut inode1 = [0u8; crate::inode_format::INODE_SLOT_SIZE];
            inode1.fill(0x22);

            let ops = vec![
                // Adjacent / nearby bitmap bits (coalesced into a single pwrite)
                MetadataOp::SetInodeBitmap {
                    inode_id: 2,
                    allocated: true,
                },
                MetadataOp::SetInodeBitmap {
                    inode_id: 9,
                    allocated: true,
                },
                MetadataOp::SetDataBitmapRange {
                    start_block: blk,
                    count: 3,
                    allocated: true,
                },
                MetadataOp::SetDataBitmap {
                    block_id: blk + 20,
                    allocated: true,
                },
                // Adjacent inode writes
                MetadataOp::WriteInode {
                    inode_id: 1,
                    inode_bytes: Box::new(inode1),
                },
                MetadataOp::WriteInode {
                    inode_id: 0,
                    inode_bytes: Box::new(inode0),
                },
                // Overlapping WriteBlockSlice ops: #1 (later offset [0..16]) written BEFORE #2 ([4..8]),
                // then #3 ([0..4]) -> final bytes [0..16] must match #1,#2,#3 sequential application!
                MetadataOp::WriteBlockSlice {
                    block_id: blk,
                    offset: 4,
                    data: vec![0xAA; 4],
                },
                MetadataOp::WriteBlockSlice {
                    block_id: blk,
                    offset: 0,
                    data: vec![0xBB; 16],
                },
                MetadataOp::WriteBlockSlice {
                    block_id: blk,
                    offset: 4,
                    data: vec![0xCC; 4],
                },
            ];
            backing.apply_journal_ops(&sb, &ops).unwrap();

            let ib = backing.inode_bitmap_slice(&sb).unwrap();
            assert_ne!(ib[0] & (1 << 2), 0);
            assert_ne!(ib[1] & (1 << 1), 0);
            backing
                .with_block(sb.inode_bitmap_block, |cached| {
                    assert_ne!(cached[0] & (1 << 2), 0);
                    assert_ne!(cached[1] & (1 << 1), 0);
                })
                .unwrap();

            let db = backing.data_bitmap_slice(&sb).unwrap();
            assert_eq!(db[0] & 0x07, 0x07);
            assert_ne!(db[2] & (1 << 4), 0);

            let mut read_blk = [0u8; 16];
            backing
                .read_exact_at(blk * BLOCK_SIZE as u64, &mut read_blk)
                .unwrap();
            assert_eq!(&read_blk[0..4], &[0xBB; 4]);
            assert_eq!(&read_blk[4..8], &[0xCC; 4]);
            assert_eq!(&read_blk[8..16], &[0xBB; 8]);

            // Rollback test when pwrite fails on read-only FD swap.
            let ro = OpenOptions::new().read(true).open(&path).unwrap();
            backing.replace_file_for_test(ro);
            let fail_ops = vec![
                MetadataOp::SetInodeBitmap {
                    inode_id: 5,
                    allocated: true,
                },
                MetadataOp::SetDataBitmapRange {
                    start_block: blk + 30,
                    count: 2,
                    allocated: true,
                },
            ];
            assert!(backing.apply_journal_ops(&sb, &fail_ops).is_err());
            let ib_after = backing.inode_bitmap_slice(&sb).unwrap();
            assert_eq!(ib_after[0] & (1 << 5), 0);
            let db_after = backing.data_bitmap_slice(&sb).unwrap();
            let bm_after = crate::bitmap::BitmapRef::new(db_after);
            assert!(!bm_after.get(30));
            assert!(!bm_after.get(31));
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn file_io_journal_append_coalesces_header_and_frame_at_zero_only() {
        use crate::journal::{JournalRing, MetadataOp};

        let path = std::env::temp_dir().join(format!(
            "oifs_file_io_append_coalesce_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let total_size = 512 * 1024u64;
        let sb = SuperBlock::new_journaled(total_size / BLOCK_SIZE as u64);
        let bs = sb.block_size as u64;
        let journal_off = sb.journal_header_block() * BLOCK_SIZE as u64;
        {
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.set_len(total_size).unwrap();
            let mut backing = ImageBacking::open(&f, StorageMode::FileIo).unwrap();
            let sb_bytes = bincode::serialize(&sb).unwrap();
            backing.write_all_at(0, &sb_bytes).unwrap();
            backing.configure_regions(&sb).unwrap();
            {
                let mut reg = backing.journal_region_mut(&sb).unwrap();
                JournalRing::create(&mut reg, bs).unwrap();
                reg.mark_full();
                reg.flush_writeback().unwrap();
            }

            // 1. First append at frame_start == 0 must coalesce header + frame into ONE pwrite.
            let _trace = crash_sim::start_file_io_trace(&path).unwrap();
            let op1 = [MetadataOp::SetInodeBitmap {
                inode_id: 1,
                allocated: true,
            }];
            {
                let mut reg = backing.journal_region_mut(&sb).unwrap();
                let (written, wrap_pad) = {
                    let mut ring = JournalRing::open(&mut reg, bs).unwrap();
                    ring.append(&op1).unwrap();
                    assert_eq!(ring.last_write().map(|(s, _)| s), Some(0));
                    (ring.last_write(), ring.last_wrap_pad())
                };
                reg.mark_append_written(bs as usize, written, wrap_pad);
                reg.flush_writeback().unwrap();
            }
            let ev1 = crash_sim::take_file_io_trace();
            let writes1: Vec<_> = ev1
                .iter()
                .filter_map(|e| match e {
                    crash_sim::FileIoTraceEvent::Write { offset, data } => {
                        Some((*offset, data.len()))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                writes1.len(),
                1,
                "Append at frame_start==0 should coalesce header+frame into 1 pwrite: {writes1:?}"
            );
            assert_eq!(writes1[0].0, journal_off);
            assert!(writes1[0].1 > BLOCK_SIZE);

            // 2. Second append at frame_start > 0 must issue TWO writes: frame first, then 64B header.
            let op2 = [MetadataOp::SetInodeBitmap {
                inode_id: 2,
                allocated: true,
            }];
            {
                let mut reg = backing.journal_region_mut(&sb).unwrap();
                let (written, wrap_pad) = {
                    let mut ring = JournalRing::open(&mut reg, bs).unwrap();
                    ring.append(&op2).unwrap();
                    assert!(ring.last_write().unwrap().0 > 0);
                    (ring.last_write(), ring.last_wrap_pad())
                };
                reg.mark_append_written(bs as usize, written, wrap_pad);
                reg.flush_writeback().unwrap();
            }
            let ev2 = crash_sim::take_file_io_trace();
            let writes2: Vec<_> = ev2
                .iter()
                .filter_map(|e| match e {
                    crash_sim::FileIoTraceEvent::Write { offset, data } => {
                        Some((*offset, data.len()))
                    }
                    _ => None,
                })
                .collect();
            assert_eq!(
                writes2.len(),
                2,
                "Append at frame_start>0 must keep 2-step frame-then-header ordering: {writes2:?}"
            );
            assert!(writes2[0].0 >= journal_off + BLOCK_SIZE as u64);
            assert_eq!(writes2[1], (journal_off, crate::journal::JOURNAL_HEADER_LEN));

            // 3. Verify rollback when pwrite fails on a coalesced append (read-only FD swap).
            {
                let mut reg = backing.journal_region_mut(&sb).unwrap();
                let mut ring = JournalRing::open(&mut reg, bs).unwrap();
                ring.checkpoint();
                reg.mark_header_only();
                reg.flush_writeback().unwrap();
            }
            let state_before = {
                let r = backing.journal_region_ref(&sb).unwrap();
                crate::journal::JournalState::decode(&r[..crate::journal::JOURNAL_HEADER_LEN])
                    .unwrap()
            };
            let ro = OpenOptions::new().read(true).open(&path).unwrap();
            backing.replace_file_for_test(ro);
            {
                let mut reg = backing.journal_region_mut(&sb).unwrap();
                let (written, wrap_pad) = {
                    let mut ring = JournalRing::open(&mut reg, bs).unwrap();
                    ring.append(&op1).unwrap();
                    (ring.last_write(), ring.last_wrap_pad())
                };
                reg.mark_append_written(bs as usize, written, wrap_pad);
                assert!(reg.flush_writeback().is_err());
            }
            let state_after = {
                let r = backing.journal_region_ref(&sb).unwrap();
                crate::journal::JournalState::decode(&r[..crate::journal::JOURNAL_HEADER_LEN])
                    .unwrap()
            };
            assert_eq!(state_after, state_before);
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn file_io_zero_block_tail_updates_data_cache_without_polluting_metadata_cache() {
        let path = std::env::temp_dir().join(format!(
            "oifs_file_io_zero_tail_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);

        let total_size = 512 * 1024u64;
        let sb = SuperBlock::new(total_size / BLOCK_SIZE as u64);
        {
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.set_len(total_size).unwrap();
            let mut backing = ImageBacking::open(&f, StorageMode::FileIo).unwrap();
            let sb_bytes = bincode::serialize(&sb).unwrap();
            backing.write_all_at(0, &sb_bytes).unwrap();
            backing.configure_regions(&sb).unwrap();

            let blk = sb.data_block_start + 3;
            let off = blk * BLOCK_SIZE as u64;
            let seed = vec![0x7Eu8; BLOCK_SIZE];
            backing.write_all_at(off, &seed).unwrap();

            // Prime `DataPageCache` for `blk` (must stay NOT present in `MetadataBlockCache`).
            let mut probe = [0u8; 64];
            backing.read_data_cached(off, &mut probe).unwrap();
            assert!(!backing.metadata_cache_contains_for_test(blk));

            let slack_start = 1234usize;
            backing.zero_block_tail(blk, slack_start).unwrap();
            assert!(
                !backing.metadata_cache_contains_for_test(blk),
                "zero_block_tail must not pollute MetadataBlockCache with data blocks"
            );

            let mut disk_blk = [0u8; BLOCK_SIZE];
            backing.read_exact_at(off, &mut disk_blk).unwrap();
            assert!(disk_blk[..slack_start].iter().all(|&b| b == 0x7E));
            assert!(disk_blk[slack_start..].iter().all(|&b| b == 0));

            let mut cached_blk = [0u8; BLOCK_SIZE];
            assert!(
                backing
                    .try_read_data_cached_only(off, &mut cached_blk)
                    .is_some()
            );
            assert_eq!(cached_blk, disk_blk);
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn file_io_range_sync_strategy_and_grow_escalation() {
        assert_eq!(
            select_file_io_range_sync(true, true, false, 8192, 8192, 0, 4096),
            FileIoRangeSyncStrategy::Noop
        );
        assert_eq!(
            select_file_io_range_sync(true, false, false, 8192, 8192, 0, 0),
            FileIoRangeSyncStrategy::Noop
        );
        assert_eq!(
            select_file_io_range_sync(false, false, false, 8192, 8192, 0, 4096),
            FileIoRangeSyncStrategy::FullSyncData
        );
        assert_eq!(
            select_file_io_range_sync(true, false, true, 16384, 8192, 0, 4096),
            FileIoRangeSyncStrategy::FullSyncData
        );
        assert_eq!(
            select_file_io_range_sync(true, false, false, 16384, 8192, 4096, 4096),
            FileIoRangeSyncStrategy::FullSyncData
        );
        assert_eq!(
            select_file_io_range_sync(true, false, false, 16384, 8192, 4096, 8192),
            FileIoRangeSyncStrategy::FullSyncData
        );
        assert_eq!(
            select_file_io_range_sync(true, false, false, 16384, 16384, u64::MAX - 10, 32),
            FileIoRangeSyncStrategy::FullSyncData
        );

        let path = std::env::temp_dir().join(format!(
            "oifs_file_io_grow_sync_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let init_len = 512 * 1024u64;
        let grown_len = 1024 * 1024u64;
        {
            let f = OpenOptions::new()
                .read(true)
                .write(true)
                .create(true)
                .truncate(true)
                .open(&path)
                .unwrap();
            f.set_len(init_len).unwrap();
            let mut backing = ImageBacking::open(&f, StorageMode::FileIo).unwrap();
            assert!(!backing.uses_ranged_flush());

            f.set_len(grown_len).unwrap();
            backing.remap_after_grow(&f, grown_len).unwrap();
            assert!(!backing.uses_ranged_flush());

            backing.flush_range(0, BLOCK_SIZE).unwrap();
            if let ImageBacking::File(fb) = &backing {
                assert!(!fb.needs_full_sync.load(Ordering::Acquire));
                assert_eq!(fb.synced_len.load(Ordering::Acquire), grown_len);
            } else {
                unreachable!();
            }
            assert!(!backing.uses_ranged_flush());
        }
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn file_io_read_only_lazy_bitmap_zero_resident_memory_and_paged_queries() {
        let path = std::env::temp_dir().join(format!(
            "oifs_file_io_ro_lazy_bm_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let dm = crate::DiskManager::open_file_io(&path, 8 * 1024 * 1024).unwrap();
        let root = dm.superblock().root_inode;
        let f1 = dm
            .create_file_with_data(root, "alpha.bin", &[0x11u8; 8192], crate::disk::CompressionMode::Never)
            .unwrap();
        let f2 = dm
            .create_file_with_data(root, "beta.bin", &[0x22u8; 4096], crate::disk::CompressionMode::Never)
            .unwrap();
        dm.flush().unwrap();
        let sb = dm.superblock();
        let expected_inodes = dm.count_allocated_inodes();
        let expected_frag = dm.analyze_fragmentation().unwrap();
        drop(dm);

        let ro_file = std::fs::OpenOptions::new().read(true).open(&path).unwrap();
        let mut ro_backing = ImageBacking::open_read_only(&ro_file, StorageMode::FileIo).unwrap();
        ro_backing.configure_regions(&sb).unwrap();
        assert_eq!(ro_backing.resident_bitmap_bytes(), 0);
        assert!(ro_backing.is_inode_bit_set(&sb, root));
        assert!(ro_backing.is_inode_bit_set(&sb, f1));
        assert!(ro_backing.is_inode_bit_set(&sb, f2));
        assert!(!ro_backing.is_inode_bit_set(&sb, sb.inode_count - 1));
        assert!(!ro_backing.is_inode_bit_set(&sb, u64::MAX));
        assert_eq!(ro_backing.count_allocated_inodes(&sb), expected_inodes);

        let total_data_blocks = sb.block_count.saturating_sub(sb.data_block_start) as usize;
        let mut rem = total_data_blocks;
        let mut scanner = crate::disk::FragmentationScanState::new();
        ro_backing
            .for_each_data_bitmap_chunk(&sb, |chunk| {
                let take = rem.min(chunk.len() * 8);
                scanner.feed_slice(chunk, take);
                rem -= take;
            })
            .unwrap();
        let got_frag = scanner.finish(total_data_blocks);
        assert_eq!(got_frag.used_blocks, expected_frag.used_blocks);
        assert_eq!(got_frag.free_blocks, expected_frag.free_blocks);
        assert_eq!(got_frag.free_runs, expected_frag.free_runs);
        assert_eq!(got_frag.largest_free_run, expected_frag.largest_free_run);
        assert_eq!(
            ro_backing.resident_bitmap_bytes(),
            0,
            "Read-only point queries, inode counting, and fragmentation scan must keep bitmaps unmaterialized"
        );
        drop(ro_backing);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn file_io_lazy_rw_bitmap_materializes_on_mutation_only() {
        let path = std::env::temp_dir().join(format!(
            "oifs_file_io_rw_lazy_bm_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let dm = crate::DiskManager::open_file_io(&path, 4 * 1024 * 1024).unwrap();
        let sb = dm.superblock();
        let root = sb.root_inode;
        drop(dm);

        let f = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let mut backing = ImageBacking::open(&f, StorageMode::FileIo).unwrap();
        backing.set_lazy_bitmap_threshold_for_test(0);
        backing.configure_regions(&sb).unwrap();
        assert_eq!(backing.resident_bitmap_bytes(), 0);
        assert!(backing.is_inode_bit_set(&sb, root));
        assert_eq!(backing.count_allocated_inodes(&sb), 1);
        assert_eq!(backing.resident_bitmap_bytes(), 0);

        // First bitmap mutation materializes only the touched bitmap and persists cleanly.
        {
            let mut ib = backing.inode_bitmap_slice_mut(&sb).unwrap();
            crate::bitmap::Bitmap::new(&mut ib).set(5);
            ib.set_dirty_bits(5, 1);
            ib.flush_writeback().unwrap();
        }
        assert!(backing.resident_bitmap_bytes() >= BLOCK_SIZE);
        assert!(backing.is_inode_bit_set(&sb, 5));
        assert_eq!(backing.count_allocated_inodes(&sb), 2);
        drop(backing);

        let ro = OpenOptions::new().read(true).open(&path).unwrap();
        let mut ro_backing = ImageBacking::open_read_only(&ro, StorageMode::FileIo).unwrap();
        ro_backing.configure_regions(&sb).unwrap();
        assert!(ro_backing.is_inode_bit_set(&sb, 5));
        assert_eq!(ro_backing.count_allocated_inodes(&sb), 2);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn file_io_data_page_cache_arc_pin_cow_isolation() {
        let path = std::env::temp_dir().join(format!(
            "oifs_file_io_arc_pin_cow_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let f = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(true)
            .open(&path)
            .unwrap();
        f.set_len((BLOCK_SIZE * 16) as u64).unwrap();
        let mut backing = ImageBacking::open(&f, StorageMode::FileIo).unwrap();
        let blk = 4u64;
        let off = blk * BLOCK_SIZE as u64;
        let orig = [0x3Cu8; BLOCK_SIZE];
        backing.write_all_at(off, &orig).unwrap();

        let pinned = backing.pin_data_page(blk).unwrap().expect("FileIo cache pin");
        let pinned_again = backing.pin_data_page(blk).unwrap().expect("cache hit pin");
        assert!(Arc::ptr_eq(&pinned, &pinned_again));
        assert!(pinned.iter().all(|&b| b == 0x3C));

        // Overwrite a sub-slice while `pinned` is alive -> `Arc::make_mut` must COW-isolate.
        let patch = [0x9Au8; 64];
        backing.write_all_at(off + 128, &patch).unwrap();
        assert!(
            pinned.iter().all(|&b| b == 0x3C),
            "existing pinned Arc page must stay immutable across later writes"
        );
        let after = backing.pin_data_page(blk).unwrap().expect("post-write pin");
        assert!(!Arc::ptr_eq(&pinned, &after));
        assert_eq!(&after[128..192], &patch);
        assert!(after[..128].iter().all(|&b| b == 0x3C));
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn repro_h7_file_io_journal_rejects_unusable_inode_slot() {
        let path = std::env::temp_dir().join(format!(
            "oifs_repro_h7_file_io_{}.img",
            std::process::id()
        ));
        let _ = std::fs::remove_file(&path);
        let dm = crate::DiskManager::open_file_io(&path, 4 * 1024 * 1024).unwrap();
        let mut sb = dm.superblock();
        let usable = sb.usable_inode_count();
        assert!(usable < 32_768);
        sb.inode_count = 32_768;
        drop(dm);

        let f = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let mut backing = ImageBacking::open(&f, StorageMode::FileIo).unwrap();
        backing.configure_regions(&sb).unwrap();

        let bad_bm = crate::journal::MetadataOp::SetInodeBitmap {
            inode_id: usable,
            allocated: true,
        };
        assert!(backing.apply_journal_op(&sb, &bad_bm).is_err());
        assert!(backing.apply_journal_ops(&sb, &[bad_bm, crate::journal::MetadataOp::SetDataBitmap {
            block_id: sb.data_block_start,
            allocated: true,
        }]).is_err());

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn repro_m1_sharded_block_cache_ring_bounded_under_churn() {
        let cache = DataPageCache::new(32 * 1024 * 1024);
        let page = Arc::new([0x5Au8; BLOCK_SIZE]);

        for _ in 0..5_000 {
            cache.insert(0, Arc::clone(&page));
            cache.invalidate(0);
        }
        {
            let shard = cache.shards[DataPageCache::shard_idx(0)].read().unwrap();
            assert!(
                shard.ring.len() <= 32,
                "single-key ring leaked under churn: len={}",
                shard.ring.len()
            );
        }

        for cycle in 0..200u64 {
            let base = (cycle % 4) * 512;
            cache.insert(base, Arc::clone(&page));
            cache.invalidate_block_range(0, 1023);
        }
        for lock in cache.shards.iter() {
            let shard = lock.read().unwrap();
            assert!(
                shard.ring.len() <= 32,
                "range-invalidated shard ring leaked: len={}",
                shard.ring.len()
            );
        }

        let shard0_keys: Vec<u64> = (0u64..100_000)
            .filter(|&k| DataPageCache::shard_idx(k) == 0)
            .take(cache.max_per_shard.load(Ordering::Acquire) + 2)
            .collect();
        let hot = shard0_keys[0];
        for _ in 0..5_000 {
            cache.insert(hot, Arc::clone(&page));
            cache.invalidate(hot);
            cache.insert(hot, Arc::clone(&page));
        }
        for &k in &shard0_keys[1..] {
            cache.insert(k, Arc::clone(&page));
        }
        let shard0 = cache.shards[0].read().unwrap();
        assert_eq!(shard0.ring.len(), shard0.map.len());
    }

    #[test]
    fn repro_m5_truncate_and_remap_failure_preserves_valid_backing() {
        for mode in [StorageMode::Mmap, StorageMode::FileIo] {
            let dir = tempfile::tempdir().unwrap();
            let path = dir.path().join(format!("m5_{mode:?}.img"));
            let dm = crate::DiskManager::open_with_storage_mode(&path, 2 * 1024 * 1024, mode)
                .unwrap();
            let sb = dm.superblock();
            drop(dm);

            let rw_file = OpenOptions::new().read(true).write(true).open(&path).unwrap();
            let mut backing = ImageBacking::open(&rw_file, mode).unwrap();
            backing.configure_regions(&sb).unwrap();
            let old_len = backing.len();

            // Passing a read-only File handle causes both `set_len` and fallback `map_mut`
            // to fail; verify the fallback FileBacking stays validly sized and configured.
            let ro_file = OpenOptions::new().read(true).open(&path).unwrap();
            let err = backing.truncate_and_remap(&ro_file, 1024 * 1024, &sb);
            assert!(err.is_err());
            assert_eq!(backing.len(), old_len);
            assert!(backing.inode_bitmap_slice(&sb).is_some());
            assert!(backing.data_bitmap_slice(&sb).is_some());
        }

        // On an RW Mmap handle where `set_len` fails (e.g. `u64::MAX` exceeding signed `off_t`),
        // `truncate_and_remap` must restore `StorageMode::Mmap` and keep original length intact.
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("m5_mmap_restore.img");
        let dm = crate::DiskManager::open_with_storage_mode(&path, 2 * 1024 * 1024, StorageMode::Mmap)
            .unwrap();
        let sb = dm.superblock();
        drop(dm);
        let rw_file = OpenOptions::new().read(true).write(true).open(&path).unwrap();
        let mut backing = ImageBacking::open(&rw_file, StorageMode::Mmap).unwrap();
        backing.configure_regions(&sb).unwrap();
        let old_len = backing.len();
        assert!(backing.truncate_and_remap(&rw_file, u64::MAX, &sb).is_err());
        assert_eq!(backing.mode(), StorageMode::Mmap);
        assert_eq!(backing.len(), old_len);
        assert!(backing.inode_bitmap_slice(&sb).is_some());
        assert!(backing.data_bitmap_slice(&sb).is_some());
    }
}

#[cfg(kani)]
mod verification {
    use super::*;

    /// Formally prove that `journal_append_can_coalesce_header_and_frame` only permits
    /// coalesced header+frame writeback when the frame begins at ring offset `0`, is
    /// non-empty, and `block_size + frame_end` cannot overflow or exceed `total_len`.
    #[kani::proof]
    fn proof_journal_append_coalesce_bounds_and_safety() {
        let block_size: usize = kani::any();
        let frame_start: usize = kani::any();
        let frame_end: usize = kani::any();
        let total_len: usize = kani::any();

        let can = journal_append_can_coalesce_header_and_frame(
            block_size,
            frame_start,
            frame_end,
            total_len,
        );
        if can {
            assert_eq!(frame_start, 0);
            assert!(frame_end > 0);
            let abs_end = block_size.checked_add(frame_end).unwrap();
            assert!(abs_end <= total_len);
        }
        kani::cover!(can, "Coalesced WAL append enabled");
        kani::cover!(!can && frame_start > 0, "Non-zero ring offset keeps separate header write");
    }

    /// Formally prove that `select_file_io_range_sync` enforces durable sync invariants across
    /// arbitrary file lengths, synced watermarks, offsets, lengths, and OS/mode flags:
    /// 1. Read-only mounts and zero-length ranges always select `Noop`.
    /// 2. Every non-empty read-write range flush selects `FullSyncData` (including Linux,
    ///    never `SyncFileRange`).
    #[kani::proof]
    fn proof_file_io_range_sync_strategy_invariants() {
        let is_linux: bool = kani::any();
        let read_only: bool = kani::any();
        let needs_full_sync: bool = kani::any();
        let file_len: u64 = kani::any();
        let synced_len: u64 = kani::any();
        let offset: u64 = kani::any();
        let len: u64 = kani::any();

        let strat = select_file_io_range_sync(
            is_linux,
            read_only,
            needs_full_sync,
            file_len,
            synced_len,
            offset,
            len,
        );

        if read_only || len == 0 {
            assert_eq!(strat, FileIoRangeSyncStrategy::Noop);
        } else {
            assert_eq!(strat, FileIoRangeSyncStrategy::FullSyncData);
        }

        kani::cover!(
            matches!(strat, FileIoRangeSyncStrategy::FullSyncData) && is_linux,
            "Linux selects durable FullSyncData"
        );
        kani::cover!(
            matches!(strat, FileIoRangeSyncStrategy::Noop),
            "Read-only or zero-len selects Noop"
        );
    }

    /// Formally prove that `dirty_byte_range_for_bits` (used by `BitmapSliceMut::set_dirty_bits`)
    /// computes a valid byte range `[byte_start..byte_end)` that never exceeds `slice_len` and
    /// covers every bit in `[start_bit..start_bit + bit_count)` whenever the bit range lies
    /// within the bitmap.
    #[kani::proof]
    fn proof_bitmap_slice_mut_set_dirty_bits_coverage_and_bounds() {
        let slice_len: usize = kani::any();
        kani::assume(slice_len <= 64);
        let start_bit: usize = kani::any();
        let bit_count: usize = kani::any();

        let (byte_start, byte_end) = dirty_byte_range_for_bits(slice_len, start_bit, bit_count);

        assert!(byte_start <= slice_len);
        assert!(byte_end <= slice_len);

        if bit_count == 0 {
            assert_eq!((byte_start, byte_end), (0, 0));
            kani::cover!(true, "Zero bit_count produces empty dirty range");
        } else {
            assert!(byte_start <= byte_end);
            if let Some(end_bit) = start_bit.checked_add(bit_count)
                && end_bit <= slice_len * 8
            {
                let probe_bit: usize = kani::any();
                kani::assume(probe_bit >= start_bit && probe_bit < end_bit);
                let probe_byte = probe_bit / 8;
                assert!(probe_byte >= byte_start && probe_byte < byte_end);
                kani::cover!(byte_end - byte_start == 1, "Single-byte dirty bit range");
                kani::cover!(byte_end - byte_start > 1, "Multi-byte dirty bit range");
            }
        }
    }

    /// Formally prove that `ImageBacking::merge_sorted_nonempty_spans` outputs strictly
    /// non-empty, sorted, disjoint spans separated by `> max_gap` that cover every byte
    /// of every input interval without overflow or out-of-bounds endpoints.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_coalesce_dirty_byte_spans_invariants() {
        let n: usize = kani::any();
        kani::assume(n <= 4);
        let mut spans = [(0usize, 0usize); 4];
        let mut inputs = [(0usize, 0usize); 4];
        for i in 0..n {
            let s: usize = kani::any();
            let e: usize = kani::any();
            kani::assume(s < e && e <= 64);
            if i > 0 {
                kani::assume(inputs[i - 1].0 <= s);
            }
            spans[i] = (s, e);
            inputs[i] = (s, e);
        }
        let max_gap: usize = kani::any();

        let out_len = ImageBacking::merge_sorted_nonempty_spans(&mut spans[..n], max_gap);
        assert!(out_len <= n);

        let out = &spans[..out_len];
        for i in 0..out.len() {
            let (s, e) = out[i];
            assert!(s < e && e <= 64);
            if i + 1 < out.len() {
                let next_s = out[i + 1].0;
                assert!(e < next_s);
                assert!(e.saturating_add(max_gap) < next_s);
            }
        }

        // Every input interval [is..ie) must be completely covered by one output span.
        for &(is, ie) in &inputs[..n] {
            assert!(out.iter().any(|&(os, oe)| os <= is && ie <= oe));
        }
        kani::cover!(n >= 2 && out_len == 1, "All sorted spans merged into one");
        kani::cover!(n >= 2 && out_len >= 2, "Disjoint spans preserved");
    }

    /// Formally prove that `MetadataBlockCache::shard_idx` (`< 16`) and
    /// `DataPageCache::shard_idx` (`< 64`) are strictly in bounds for every `u64` block ID,
    /// and that the Fibonacci step `h.wrapping_add(0x9E37_79B9_7F4A_7C15)` between
    /// consecutive block IDs never collides in the top 4 bits (16 shards) or top 6 bits (64 shards).
    #[kani::proof]
    fn proof_storage_cache_shard_idx_bounds_and_mixing() {
        let block_id: u64 = kani::any();
        let meta_s = MetadataBlockCache::shard_idx(block_id);
        let data_s = DataPageCache::shard_idx(block_id);
        assert!(meta_s < MetadataBlockCache::NUM_SHARDS);
        assert!(data_s < DataPageCache::NUM_SHARDS);

        // Because (block_id + 1) * C == block_id * C + C (mod 2^64) and gcd(C, 2^64) == 1,
        // consecutive block IDs advance the 64-bit product `h` by C = 0x9E37_79B9_7F4A_7C15.
        let h: u64 = kani::any();
        let h_next = h.wrapping_add(0x9E37_79B9_7F4A_7C15);
        assert_ne!((h >> 60) as usize, (h_next >> 60) as usize);
        assert_ne!((h >> 58) as usize, (h_next >> 58) as usize);
    }

    /// Formally prove that `DataPageCache::blocks_per_shard_for_bytes` clamps against
    /// `MAX_FILE_IO_CACHE_BYTES` and cannot overflow when computing total cache capacity.
    #[kani::proof]
    fn proof_data_page_cache_blocks_per_shard_clamping_and_no_overflow() {
        let bytes: usize = kani::any();
        let per_shard = DataPageCache::blocks_per_shard_for_bytes(bytes);
        let max_per_shard = DataPageCache::blocks_per_shard_for_bytes(MAX_FILE_IO_CACHE_BYTES);

        assert!(per_shard <= max_per_shard);
        let total_blocks = per_shard.checked_mul(DataPageCache::NUM_SHARDS).unwrap();
        let total_bytes = total_blocks.checked_mul(BLOCK_SIZE).unwrap();
        assert!(total_bytes <= MAX_FILE_IO_CACHE_BYTES);

        if bytes < BLOCK_SIZE {
            assert_eq!(per_shard, 0);
        } else {
            assert!(per_shard >= 1);
        }
        if bytes >= MAX_FILE_IO_CACHE_BYTES {
            assert_eq!(per_shard, max_per_shard);
        }
    }

    /// Formally prove read-only storage access policy invariants across all operation kinds
    /// and storage modes:
    /// 1. When `read_only` is `true`, EVERY mutating operation (`Write`, `BitmapWrite`,
    ///    `JournalWrite`, `Flush`) is strictly forbidden, while every read operation (`Read`,
    ///    `BitmapRead`, `JournalRead`) remains permitted.
    /// 2. Zero-copy mmap slicing depends strictly on `StorageMode::Mmap` and stays enabled
    ///    under `MmapReadOnly` (`PROT_READ`), while remaining disabled under `StorageMode::FileIo`.
    #[kani::proof]
    fn proof_read_only_storage_access_invariants() {
        let read_only: bool = kani::any();
        let op_tag: u8 = kani::any();
        kani::assume(op_tag < 7);
        let op = match op_tag {
            0 => StorageOpKind::Read,
            1 => StorageOpKind::Write,
            2 => StorageOpKind::BitmapRead,
            3 => StorageOpKind::BitmapWrite,
            4 => StorageOpKind::JournalRead,
            5 => StorageOpKind::JournalWrite,
            _ => StorageOpKind::Flush,
        };

        let allowed = storage_op_permitted(read_only, op);
        let is_read_op = matches!(
            op,
            StorageOpKind::Read | StorageOpKind::BitmapRead | StorageOpKind::JournalRead
        );
        if read_only {
            assert_eq!(
                allowed, is_read_op,
                "Read-only backing must allow all reads and reject all writes/flushes"
            );
        } else {
            assert!(allowed, "Read-write backing must permit all operations");
        }

        let mode = if kani::any::<bool>() {
            StorageMode::Mmap
        } else {
            StorageMode::FileIo
        };
        assert_eq!(
            storage_mmap_zero_copy_permitted(mode, read_only),
            mode == StorageMode::Mmap
        );
        kani::cover!(
            read_only && mode == StorageMode::Mmap && !allowed,
            "Read-only Mmap write rejected"
        );
        kani::cover!(
            read_only && mode == StorageMode::Mmap && allowed,
            "Read-only Mmap read permitted"
        );
        kani::cover!(
            read_only && mode == StorageMode::FileIo && !allowed,
            "Read-only FileIo write rejected"
        );
    }

    /// Formally prove that `crash_sim::FaultRuleState` triggers deterministically and
    /// monotonically according to `FaultTarget` and `FaultSchedule`:
    /// 1. Non-matching operations never advance `ops_seen` or trigger a fault.
    /// 2. `FailNth(n)` triggers at most once, strictly on the `n`-th matching op (`n >= 1`),
    ///    and never triggers for `n == 0`.
    /// 3. `FailFrom(n)` triggers on every matching op `>= n` (`n >= 1`) and never before `n`.
    /// 4. `faults_injected <= ops_seen` is strictly preserved at every step.
    #[kani::proof]
    #[kani::unwind(6)]
    fn proof_fault_injector_schedule_exact_and_bounded() {
        let target = match kani::any::<u8>() % 6 {
            0 => crash_sim::FaultTarget::AnyWriteOrSync,
            1 => crash_sim::FaultTarget::WriteOnly,
            2 => crash_sim::FaultTarget::SyncOnly,
            3 => crash_sim::FaultTarget::ReadOnly,
            4 => crash_sim::FaultTarget::SetLenOnly,
            _ => crash_sim::FaultTarget::AnyOp,
        };
        let n: usize = kani::any();
        kani::assume(n <= 4);
        let is_from: bool = kani::any();
        let schedule = if is_from {
            crash_sim::FaultSchedule::FailFrom(n)
        } else {
            crash_sim::FaultSchedule::FailNth(n)
        };
        let kind = match kani::any::<u8>() % 3 {
            0 => crash_sim::FaultErrorKind::IoError,
            1 => crash_sim::FaultErrorKind::NoSpace,
            _ => crash_sim::FaultErrorKind::TornWrite { keep_bytes: 512 },
        };

        let mut state = crash_sim::FaultRuleState::new(target, schedule, kind);
        let mut expected_matched = 0usize;
        let mut expected_faults = 0usize;

        for _ in 0..4 {
            let op = match kani::any::<u8>() % 4 {
                0 => crash_sim::FaultOp::Read {
                    offset: 0,
                    len: 4096,
                },
                1 => crash_sim::FaultOp::Write {
                    offset: 0,
                    len: 4096,
                },
                2 => crash_sim::FaultOp::Sync,
                _ => crash_sim::FaultOp::SetLen { new_len: 4096 },
            };
            let prev_stats = state.stats();
            let matched = target.matches(op);
            let res = state.step(op);
            let post_stats = state.stats();

            if !matched {
                assert!(res.is_none());
                assert_eq!(post_stats, prev_stats);
            } else {
                expected_matched += 1;
                assert_eq!(post_stats.ops_seen, expected_matched);
                let should_trigger = match schedule {
                    crash_sim::FaultSchedule::FailNth(k) => k > 0 && expected_matched == k,
                    crash_sim::FaultSchedule::FailFrom(k) => k > 0 && expected_matched >= k,
                };
                if should_trigger {
                    expected_faults += 1;
                    assert_eq!(res, Some(kind));
                } else {
                    assert!(res.is_none());
                }
            }
            assert_eq!(post_stats.faults_injected, expected_faults);
            assert!(post_stats.faults_injected <= post_stats.ops_seen);
        }
    }
}
