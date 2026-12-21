//! # OIFS — O's Inode File System
//!
//! A high-performance, single-file POSIX-like inode filesystem engine in Rust
//! (Edition 2024). OIFS packs directories, files, metadata WAL v2 journaling,
//! `XAES-256-GCM` / `XChaCha20-Poly1305` encryption, SIMD numerical compression
//! filters, embedded MVCC KV tables, columnar numeric storage, and FUSE/NFSv3
//! mount engines inside a single portable `.img` file.
//!
//! ## Choosing an Entry Point
//!
//! | Workload | Recommended API |
//! | :--- | :--- |
//! | Single-process read/write or read-only container | [`OpenOptions`] → [`DiskManager`] (+ [`ReadSession`] / [`FileReadHandle::cursor`]) |
//! | Daemonless multi-process / NFS / Lustre / 1,000+ images | [`SharedVolume`] + [`SharedImagePool`] (+ [`SharedFileCursor`] / [`SharedWriteCursor`]) |
//! | Embedded LSM-Lite / WiscKey KV store inside `.img` | [`DiskManager::kv_open_table`] → [`KvTable`] / [`KvSnapshot`] |
//! | Columnar numeric analytics with `ZoneMap` pruning | [`ColumnWriter`] / [`ColumnReader`] |
//! | Native OS mounting | [`OifsFuseFs`] (FUSE ABI v7.28) / [`OifsNfsServer`] (loopback NFSv3) |
//!
//! ## Quick Start
//!
//! ```
//! use std::io::{Read, Seek, SeekFrom};
//! use oifs::prelude::*;
//!
//! let path = std::env::temp_dir().join(format!("oifs_doctest_{}.img", std::process::id()));
//! let _ = std::fs::remove_file(&path);
//!
//! let dm = OpenOptions::new()
//!     .size_mb(8)
//!     .journal(true)
//!     .open(&path)?;
//!
//! let id = dm.create_file_with_data(0, "hello.txt", b"hello oifs!", CompressionMode::Never)?;
//! let session = dm.begin_read();
//! let handle = session.open_file(id)?;
//! let mut cursor = handle.cursor();
//! cursor.seek(SeekFrom::Start(6))?;
//! let mut out = String::new();
//! cursor.read_to_string(&mut out)?;
//! assert_eq!(out, "oifs!");
//! drop(handle);
//! drop(session);
//! drop(dm);
//!
//! let _ = std::fs::remove_file(&path);
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
//!
//! ## Cargo Feature Flags
//!
//! - `cli` *(default)*: builds the `oifs` CLI binary (`clap`).
//! - `io_uring` *(default, Linux only)*: enables the Linux `io_uring` read backend.
//! - `mcp`: builds the local `oifs_mcp` stdio JSON-RPC server.
//! - `blosc2`: enables optional native C-Blosc2 interop wrappers.

pub mod allocator;
pub mod auto_defrag;
pub mod bitmap;
pub mod columnar;
pub mod directory;
pub mod disk;
pub mod encryption;
pub mod ffi;
pub mod filters;
pub mod fuse;
pub mod inode;
pub mod inode_format;
pub mod io_adapters;
pub mod io_engine;
pub mod ipc;
pub mod journal;
pub mod keyslot;
pub mod kv;
pub mod metrics;
pub mod nfs;
pub mod open_options;
pub mod session;
pub mod shared_lock;
pub mod shared_pool;
pub mod shared_volume;
pub mod storage;
pub mod superblock;
pub(crate) mod sync;
pub mod xattr;
pub mod zstd_pool;

pub use auto_defrag::{AutoDefragConfig, AutoDefragStats};
pub use columnar::{
    COLUMNAR_MAGIC, ColumnChunkMeta, ColumnData, ColumnEncoding, ColumnQueryResult, ColumnReader,
    ColumnSlice, ColumnSpec, ColumnType, ColumnWriteStats, ColumnWriter, ColumnarError,
    ColumnarFooter, ColumnarHeader, DEFAULT_ROW_GROUP_ROWS, RowPredicate, ScalarPred, ScalarValue,
    ZoneMap,
};
pub use disk::{
    AutoGrowConfig, BatchCommitResult, BatchOp, CloneMethod, CompressionMode, CreateOrOpenOutcome,
    DiskManager, DiskManagerError, DurabilityMode, FileReadHandle, LogicalRun, OifsAsyncTask,
    PinnedReadSlice, ReadRequest, ReadSession, ReflinkFallback, RenameOutcome, ResizeMethod,
    ResizeStats, ScrubIssue, ScrubIssueKind, ScrubReport, SeekWhence, SpliceOptions,
    SplicePartition, SpliceStats, SpliceTrimMode, TransferMethod, TransferOptions, TransferStats,
    VacuumOptions, VacuumStats, WriteBatch,
};
#[doc(hidden)]
pub use disk::{
    can_splice_fast_path, canonical_file_id, classify_reflink_errno,
    clear_unsupported_reflink_cache, coalesce_logical_runs, combine_transfer_tier,
    is_reflink_device_pair_unsupported, mark_reflink_device_pair_unsupported, plan_splice_partition,
    punch_host_file_blocks, punch_table_slot, push_logical_block_run, rebase_chunk_entry,
    seek_sparse_offset, shift_table_collapse, should_use_raw_fast_path, slot_reads_as_zero,
    transfer_byte_range,
};
pub use encryption::EncryptionCipher;
pub use filters::{FilterConfig, FilterPipeline, FilterType};
pub use fuse::{FuseAttr, FuseDirEntry, FuseMountOptions, OifsFuseFs};
pub use inode_format::INODE_FORMAT_V2;
pub use io_adapters::{FileReadCursor, SharedFileCursor, SharedWriteCursor};
pub use io_engine::IoBackend;
pub use ipc::{MasterInfo, SessionEvent, SessionMode};
pub use journal::{JournalState, MetadataOp, Transaction};
pub use keyslot::{
    Argon2Params, KemUnwrapper, KemWrapper, KeyslotInfo, KeyslotKind, KeyslotTable,
};
pub use kv::{
    KvCompactStats, KvEntry, KvError, KvOptions, KvPinnedRangeIter, KvRangeIter, KvReadSession,
    KvSnapshot, KvStats, KvTable, KvValue, KvWriteBatch,
};
pub use metrics::{CacheMetrics, LatencyStats, OifsMetricsSnapshot};
pub use nfs::{NfsFileHandle, NfsMountOptions, OifsNfsFs, OifsNfsServer};
pub use open_options::OpenOptions;
pub use session::{OifsSession, SessionError};
pub use shared_lock::{
    EffectiveCoherence, OpenWriteBehavior, PathWalkMode, SharedCoherenceMode, SharedDiskOptions,
};
pub use shared_pool::{SharedImagePool, SharedPoolConfig, SharedPoolStats};
pub use shared_volume::{
    SharedFileReader, SharedFileWriter, SharedVolume, SharedVolumeMetrics, SharedWriteBatch,
};
pub use storage::StorageMode;
pub use xattr::{XATTR_CREATE, XATTR_REPLACE};
pub use zstd_pool::{MAX_ZSTD_DICT_BYTES, ZstdDictRegistry};

/// Convenient re-exports for everyday Rust library usage (`use oifs::prelude::*;`).
pub mod prelude {
    pub use crate::columnar::{
        ColumnReader, ColumnSlice, ColumnSpec, ColumnType, ColumnWriter, RowPredicate, ScalarPred,
        ScalarValue,
    };
    pub use crate::disk::{
        AutoGrowConfig, CompressionMode, DiskManager, DiskManagerError, DurabilityMode,
        FileReadHandle, ReadSession, WriteBatch,
    };
    pub use crate::encryption::EncryptionCipher;
    pub use crate::filters::FilterConfig;
    pub use crate::io_adapters::{FileReadCursor, SharedFileCursor, SharedWriteCursor};
    pub use crate::kv::{KvOptions, KvSnapshot, KvTable, KvWriteBatch};
    pub use crate::open_options::OpenOptions;
    pub use crate::shared_lock::SharedDiskOptions;
    pub use crate::shared_pool::{SharedImagePool, SharedPoolConfig};
    pub use crate::shared_volume::{
        SharedFileReader, SharedFileWriter, SharedVolume, SharedWriteBatch,
    };
    pub use crate::storage::StorageMode;
}

pub const BLOCK_SIZE: usize = 4096;

/// Cache-line (128 B) padding wrapper to prevent false sharing across CPU cores
/// (covers both 128-byte Apple Silicon and 64-byte x86_64 cache lines).
#[repr(align(128))]
#[derive(Debug, Default)]
pub(crate) struct CachePadded<T>(pub(crate) T);

impl<T> CachePadded<T> {
    #[inline]
    pub(crate) const fn new(val: T) -> Self {
        Self(val)
    }

    #[allow(dead_code)]
    #[inline]
    pub(crate) fn into_inner(self) -> T {
        self.0
    }
}

impl<T> std::ops::Deref for CachePadded<T> {
    type Target = T;
    #[inline]
    fn deref(&self) -> &T {
        &self.0
    }
}

impl<T> std::ops::DerefMut for CachePadded<T> {
    #[inline]
    fn deref_mut(&mut self) -> &mut T {
        &mut self.0
    }
}

/// Lock a mutex, recovering from poisoning.
///
/// Poisoning means some thread panicked while holding the lock. For a lock that
/// only guards reconstructible in-memory state (caches, registries, a mutex used
/// purely to serialize work), the guarded data is still valid — and propagating
/// the poison would leave the subsystem **permanently** unusable, since every
/// later acquisition would fail the same way. One unrelated panic anywhere would
/// brick that subsystem for the life of the process.
///
/// Deliberately **not** a blanket rule: only use this where a panic mid-critical-
/// section cannot leave the data inconsistent. A lock guarding a stream that may
/// be mid-frame, for instance, must propagate the panic instead — recovering there
/// would silently desynchronize the protocol.
pub(crate) fn lock_unpoisoned<T>(m: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Acquire a read lock, recovering from poisoning.
///
/// Same rationale as [`lock_unpoisoned`], for read-only snapshots of state
/// that a panic cannot leave inconsistent.
pub(crate) fn read_unpoisoned<T>(r: &std::sync::RwLock<T>) -> std::sync::RwLockReadGuard<'_, T> {
    r.read().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Acquire a write lock, recovering from poisoning.
///
/// Only use this where a panic mid-critical-section cannot leave the guarded
/// data inconsistent. The `DiskManager` inner state, for instance, guards
/// on-disk consistency and therefore keeps propagating the poison.
///
/// No call site exists yet (the auto-defrag coordinator only needs a read-only
/// snapshot of the superblock), so the helper is kept for symmetry with
/// [`lock_unpoisoned`] and [`read_unpoisoned`].
#[allow(dead_code)]
pub(crate) fn write_unpoisoned<T>(r: &std::sync::RwLock<T>) -> std::sync::RwLockWriteGuard<'_, T> {
    r.write().unwrap_or_else(std::sync::PoisonError::into_inner)
}

/// Retries a fallible I/O operation whenever it fails with `ErrorKind::Interrupted` (`EINTR`).
///
/// Ensures library callers embedded in host processes with frequent signals (e.g., `SIGALRM`,
/// `SIGPROF`, `SIGVTALRM`, `SIGUSR1` without `SA_RESTART`) never observe spurious `EINTR`
/// failures from syscalls such as `msync`, `fdatasync`, `fcntl`, `fstat`, or `connect`.
#[inline]
pub(crate) fn retry_eintr<T, F>(mut f: F) -> std::io::Result<T>
where
    F: FnMut() -> std::io::Result<T>,
{
    loop {
        match f() {
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            other => return other,
        }
    }
}

/// Fast non-cryptographic Fibonacci hasher (`0x517cc1b727220a95`) for integer-keyed
/// and internal in-memory hash tables (`FxHashMap` / `FxHashSet`).
pub mod fx_hash {
    use std::collections::{HashMap, HashSet};
    use std::hash::{BuildHasherDefault, Hasher};

    #[derive(Default, Clone)]
    pub struct FxHasher {
        hash: usize,
    }

    const K: usize = 0x517cc1b727220a95usize;

    impl FxHasher {
        #[inline]
        fn add(&mut self, i: usize) {
            self.hash = (self.hash.rotate_left(5) ^ i).wrapping_mul(K);
        }
    }

    impl Hasher for FxHasher {
        #[inline]
        fn write(&mut self, mut bytes: &[u8]) {
            while bytes.len() >= 8 {
                let mut buf = [0u8; 8];
                buf.copy_from_slice(&bytes[..8]);
                self.add(u64::from_ne_bytes(buf) as usize);
                bytes = &bytes[8..];
            }
            if bytes.len() >= 4 {
                let mut buf = [0u8; 4];
                buf.copy_from_slice(&bytes[..4]);
                self.add(u32::from_ne_bytes(buf) as usize);
                bytes = &bytes[4..];
            }
            if bytes.len() >= 2 {
                let mut buf = [0u8; 2];
                buf.copy_from_slice(&bytes[..2]);
                self.add(u16::from_ne_bytes(buf) as usize);
                bytes = &bytes[2..];
            }
            if let Some(&b) = bytes.first() {
                self.add(b as usize);
            }
        }

        #[inline]
        fn write_u8(&mut self, i: u8) {
            self.add(i as usize);
        }

        #[inline]
        fn write_u16(&mut self, i: u16) {
            self.add(i as usize);
        }

        #[inline]
        fn write_u32(&mut self, i: u32) {
            self.add(i as usize);
        }

        #[inline]
        fn write_u64(&mut self, i: u64) {
            self.add(i as usize);
        }

        #[inline]
        fn write_usize(&mut self, i: usize) {
            self.add(i);
        }

        #[inline]
        fn finish(&self) -> u64 {
            self.hash as u64
        }
    }

    pub type FxBuildHasher = BuildHasherDefault<FxHasher>;
    pub type FxHashMap<K, V> = HashMap<K, V, FxBuildHasher>;
    pub type FxHashSet<T> = HashSet<T, FxBuildHasher>;
}

pub use fx_hash::{FxHashMap, FxHashSet};
